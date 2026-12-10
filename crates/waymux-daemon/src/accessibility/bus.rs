// SPDX-License-Identifier: Apache-2.0

use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use zbus::address::transport::{Unix, UnixSocket};
use zbus::{connection, Connection};

use super::atspi::{proxy, Atspi};

pub(crate) struct Bus {
    session_address: String,
    atspi_address: String,
    pub(super) atspi: Atspi,
    _process: BusProcess,
}

impl Bus {
    pub(crate) async fn start(runtime_dir: &Path, display: &OsStr) -> Result<Self> {
        let runtime = tempfile::Builder::new()
            .prefix("a")
            .tempdir_in(runtime_dir)?;
        let socket = Unix::new(UnixSocket::File(runtime.path().join("bus")));
        let mut cmd = Command::new("dbus-daemon");
        crate::registry::client_environment(&mut cmd, runtime_dir, display);
        cmd.current_dir(runtime_dir)
            // The AT-SPI launcher may update its settings. Never touch the host's dconf.
            .env("GSETTINGS_BACKEND", "memory")
            // The private bus has no systemd user manager for dbus-broker activation.
            .env("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .arg(format!("--address={socket}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let mut process = BusProcess {
            child: cmd.spawn().context("start private dbus-daemon")?,
            _runtime: runtime,
        };
        let stdout = process
            .child
            .stdout
            .take()
            .context("missing bus address pipe")?;
        let mut stdout = BufReader::new(stdout);
        let mut address = String::new();
        tokio::time::timeout(Duration::from_secs(3), stdout.read_line(&mut address))
            .await
            .context("private D-Bus did not start in time")??;
        let session_address = address.trim_end().to_owned();
        ensure!(
            !session_address.is_empty(),
            "private dbus-daemon did not provide an address"
        );
        let session = connect(&session_address)
            .await
            .context("connect to private D-Bus")?;
        let launcher = proxy(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus").await?;
        let atspi_address: String = launcher
            .call("GetAddress", &())
            .await
            .context("activate org.a11y.Bus on the private session bus (install at-spi2-core)")?;
        let atspi = Atspi::new(
            connect(&atspi_address)
                .await
                .context("connect to private AT-SPI bus")?,
        );
        atspi
            .check_registry()
            .await
            .context("activate the private AT-SPI registry")?;
        Ok(Self {
            session_address,
            atspi_address,
            atspi,
            _process: process,
        })
    }

    pub(crate) fn configure_client(&self, cmd: &mut Command) {
        cmd.env("DBUS_SESSION_BUS_ADDRESS", &self.session_address)
            .env("AT_SPI_BUS_ADDRESS", &self.atspi_address)
            .env("ATSPI_DISABLE_P2P", "1")
            .env("GTK_A11Y", "atspi")
            .env("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE")
            .env_remove("NO_AT_BRIDGE");
    }
}

async fn connect(address: &str) -> Result<Connection> {
    Ok(connection::Builder::address(address)?
        .method_timeout(Duration::from_secs(3))
        .build()
        .await?)
}

struct BusProcess {
    child: Child,
    _runtime: TempDir,
}

impl Drop for BusProcess {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            // SAFETY: this child is the leader of its own group, and hasn't
            // been waited on. The group includes activated AT-SPI processes.
            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) };
        }
    }
}
