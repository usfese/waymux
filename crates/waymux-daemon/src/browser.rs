// SPDX-License-Identifier: Apache-2.0

//! Automation of a private Chromium instance through a session-owned CDP pipe.

mod cdp;
mod frames;
mod page;
mod profile;

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use waymux_protocol::BrowserOperation;

use self::cdp::{Cdp, Request};

/// A browser process and all local state for one Waymux session.
pub(crate) struct Browser {
    child: Child,
    cdp: Cdp,
    scope: tempfile::TempDir,
    _socket_tmp: tempfile::TempDir,
    _profile: Option<profile::Profile>,
    tabs: HashMap<String, Tab>,
    references: page::References,
}

struct Tab {
    session: String,
    frames: HashMap<String, String>,
}

/// Dispatch an operation while the caller holds the session's browser lock.
pub(crate) async fn execute(
    slot: &mut Option<Browser>,
    inner_socket: &Path,
    op: BrowserOperation,
) -> Result<Value> {
    match op {
        BrowserOperation::Start {
            executable,
            profile,
        } => {
            if let Some(browser) = slot.as_mut() {
                ensure!(
                    browser
                        .child
                        .try_wait()
                        .context("check Chromium process")?
                        .is_some(),
                    "a browser is already running in this session"
                );
            }
            drop(slot.take());
            let (browser, version) =
                Browser::start(Path::new(&executable), inner_socket, profile.as_deref()).await?;
            *slot = Some(browser);
            Ok(json!({ "browser": version, "profile": profile }))
        }
        BrowserOperation::Stop => {
            let graceful = match slot.take() {
                Some(browser) => browser.shutdown().await,
                None => true,
            };
            Ok(json!({ "stopped": true, "graceful": graceful }))
        }
        _ => {
            // If the dispatcher is cancelled during a pipe write, drop the
            // process rather than reusing a pipe with a partial request.
            let mut browser = slot
                .take()
                .context("no browser is running in this session")?;
            let result = browser.operate(op).await;
            if browser.cdp.is_connected() {
                *slot = Some(browser);
            }
            result
        }
    }
}

impl Browser {
    async fn start(
        executable: &Path,
        inner_socket: &Path,
        name: Option<&str>,
    ) -> Result<(Self, String)> {
        ensure!(
            executable.is_absolute(),
            "browser executable must be an absolute path"
        );
        // SAFETY: geteuid has no inputs or memory preconditions.
        ensure!(
            unsafe { libc::geteuid() } != 0,
            "Chromium requires an unprivileged user and a working sandbox"
        );
        ensure!(
            inner_socket.is_absolute(),
            "session Wayland socket must be an absolute path"
        );
        let session_dir = inner_socket
            .parent()
            .context("session Wayland socket has no parent")?;
        let profile = name.map(profile::Profile::acquire).transpose()?;
        let scope = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .prefix("browser-")
            .tempdir_in(session_dir)
            .context("create private Chromium directory")?;
        // Chromium binds SingletonSocket inside a generated TMPDIR subdirectory.
        // Unlike the session's Wayland socket, this path includes Chromium's
        // generated suffix, so it needs a separate, short private base.
        let socket_tmp = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .prefix("waymux-chromium-")
            .tempdir_in("/tmp")
            .context("create private Chromium socket directory")?;
        let downloads = scope.path().join("downloads");
        tokio::fs::create_dir(&downloads)
            .await
            .context("create private Chromium download directory")?;

        let mut profile_arg = std::ffi::OsString::from("--user-data-dir=");
        if let Some(profile) = &profile {
            profile_arg.push(profile.path());
        } else {
            profile_arg.push(scope.path().join("profile"));
        }

        let (parent, child) =
            StdUnixStream::pair().context("create Chromium debugging socketpair")?;
        parent.set_nonblocking(true)?;
        let stream = UnixStream::from_std(parent)?;
        // Keep the remap source above fd 4 so neither dup2 overwrites it.
        // SAFETY: child owns an open descriptor; fcntl returns a new owned descriptor.
        let fd = unsafe { libc::fcntl(child.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5) };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("duplicate Chromium debugging socket");
        }
        // SAFETY: fd is a fresh descriptor obtained above and has no other owner.
        let child_pipe = unsafe { OwnedFd::from_raw_fd(fd) };

        let mut command = Command::new(executable);
        command
            .args([
                "--remote-debugging-pipe",
                "--ozone-platform=wayland",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-crash-reporter",
                "--disable-extensions",
                "--disable-gpu",
                "--disable-dev-shm-usage",
                "--disable-sync",
            ])
            .arg(profile_arg)
            .arg("about:blank")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", scope.path())
            .env("TMPDIR", socket_tmp.path())
            .env("XDG_RUNTIME_DIR", scope.path())
            .env("WAYLAND_DISPLAY", inner_socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .process_group(0)
            .kill_on_drop(true);
        for key in ["LANG", "LC_ALL", "LIBGL_ALWAYS_SOFTWARE", "GALLIUM_DRIVER"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        // SAFETY: The owned descriptor is open for the entire spawn. The hook
        // only performs async-signal-safe dup2 and captures errno without
        // allocating or taking locks. Chromium reads fd 3 and writes fd 4.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(child_pipe.as_raw_fd(), 3) < 0
                    || libc::dup2(child_pipe.as_raw_fd(), 4) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let process = command
            .spawn()
            .with_context(|| format!("launch Chromium at {}", executable.display()))?;
        // Close the parent copies of the Chromium endpoint; otherwise a child
        // exit would not produce EOF on the debugging stream.
        drop(command);
        drop(child);

        let mut browser = Self {
            child: process,
            cdp: Cdp::new(stream),
            scope,
            _socket_tmp: socket_tmp,
            _profile: profile,
            tabs: HashMap::new(),
            references: page::References::default(),
        };
        let version: BrowserVersion = browser
            .cdp
            .handshake()
            .await
            .context("initialize Chromium debugging pipe (check the executable and sandbox)")?;
        let download_path = downloads
            .to_str()
            .context("Chromium download path is not UTF-8")?;
        browser
            .cdp
            .ack(
                None,
                Request::SetDownloadBehavior {
                    behavior: "allowAndName",
                    download_path,
                    events_enabled: true,
                },
            )
            .await
            .context("enable scoped Chromium downloads")?;
        Ok((browser, version.product))
    }

    pub(crate) async fn shutdown(mut self) -> bool {
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            // Closing can produce EOF instead of a CDP reply; wait for the
            // actual process status before releasing the profile lease.
            let _ = self.cdp.ack(None, Request::CloseBrowser).await;
            self.child.wait().await
        })
        .await;
        if let Ok(Ok(status)) = closed {
            return status.success();
        }
        self.kill_group();
        let _ = self.child.wait().await;
        false
    }

    async fn operate(&mut self, op: BrowserOperation) -> Result<Value> {
        match op {
            BrowserOperation::Tabs => {
                let targets: Targets = self.cdp.request(None, Request::GetTargets).await?;
                self.prune_closed_tabs(&targets.target_infos);
                let tabs: Vec<_> = targets
                    .target_infos
                    .into_iter()
                    .filter(|info| info.kind == "page")
                    .map(|info| json!({ "id": info.id, "url": info.url, "title": info.title }))
                    .collect();
                Ok(json!({ "tabs": tabs }))
            }
            BrowserOperation::NewTab { url } => {
                page::check_url(&url)?;
                let target: CreatedTarget = self
                    .cdp
                    .request(None, Request::CreateTarget { url: "about:blank" })
                    .await?;
                let result = self
                    .on_tab(&target.target_id, page::Operation::Navigate(&url))
                    .await;
                if result.is_err() && self.cdp.is_connected() {
                    // Preserve the original navigation error, but don't leave a failed new tab behind.
                    let _: Result<ClosedTarget> = self
                        .cdp
                        .request(
                            None,
                            Request::CloseTarget {
                                target_id: &target.target_id,
                            },
                        )
                        .await;
                    self.forget_tab(&target.target_id);
                }
                result
            }
            BrowserOperation::Navigate { tab, url } => {
                page::check_url(&url)?;
                self.on_tab(&tab, page::Operation::Navigate(&url)).await
            }
            BrowserOperation::Frames { tab } => Ok(self.frame_catalog(&tab).await?.listing(&tab)),
            BrowserOperation::Snapshot { tab, frame } => {
                let catalog = self.frame_catalog(&tab).await?;
                page::read_snapshot(
                    &mut self.cdp,
                    &catalog,
                    &mut self.references,
                    &tab,
                    frame.as_deref(),
                )
                .await
            }
            BrowserOperation::Screenshot { tab } => {
                self.on_tab(&tab, page::Operation::Screenshot).await
            }
            BrowserOperation::Click {
                tab,
                selector,
                reference,
            } => {
                self.element_action(
                    &tab,
                    selector.as_deref(),
                    reference.as_deref(),
                    page::Action::Click,
                )
                .await
            }
            BrowserOperation::Type {
                tab,
                selector,
                reference,
                text,
            } => {
                self.element_action(
                    &tab,
                    selector.as_deref(),
                    reference.as_deref(),
                    page::Action::Type(&text),
                )
                .await
            }
            BrowserOperation::Upload {
                tab,
                selector,
                reference,
                paths,
            } => {
                self.element_action(
                    &tab,
                    selector.as_deref(),
                    reference.as_deref(),
                    page::Action::Upload(&paths),
                )
                .await
            }
            BrowserOperation::Dialog { tab } => {
                let session = self.tab_session(&tab).await?;
                Ok(json!({ "tab": tab, "dialog": self.cdp.dialog(&session) }))
            }
            BrowserOperation::AcceptDialog { tab, id, text } => {
                self.handle_dialog(&tab, &id, true, text.as_deref()).await
            }
            BrowserOperation::DismissDialog { tab, id } => {
                self.handle_dialog(&tab, &id, false, None).await
            }
            BrowserOperation::CloseTab { tab } => {
                self.tab_info(&tab).await?;
                let result: ClosedTarget = self
                    .cdp
                    .request(None, Request::CloseTarget { target_id: &tab })
                    .await?;
                ensure!(result.success, "Chromium did not close tab {tab:?}");
                self.forget_tab(&tab);
                Ok(json!({ "tab": tab, "closed": true }))
            }
            BrowserOperation::Downloads => {
                // A browser-level round trip also consumes the download events
                // that Chromium has already written to the pipe.
                let _: BrowserVersion = self.cdp.request(None, Request::GetVersion).await?;
                Ok(self
                    .cdp
                    .downloads(&self.scope.path().join("downloads"))
                    .await)
            }
            BrowserOperation::Start { .. } | BrowserOperation::Stop => {
                unreachable!("lifecycle operations are handled by execute")
            }
        }
    }

    async fn tab_info(&mut self, tab: &str) -> Result<TargetInfo> {
        ensure!(
            !tab.is_empty() && tab.len() <= 128 && tab.bytes().all(|byte| byte.is_ascii_graphic()),
            "invalid Chromium tab id"
        );
        let info: Target = self
            .cdp
            .request(None, Request::GetTargetInfo { target_id: tab })
            .await
            .with_context(|| format!("cannot find Chromium tab {tab:?}"))?;
        ensure!(
            info.target_info.kind == "page",
            "Chromium target {tab:?} is not a tab"
        );
        Ok(info.target_info)
    }

    async fn tab_session(&mut self, tab: &str) -> Result<String> {
        // Browser-level round trips record dialog events even if a renderer is blocked.
        if let Err(error) = self.tab_info(tab).await {
            self.forget_tab(tab);
            return Err(error);
        }
        if let Some(tab) = self.tabs.get(tab) {
            return Ok(tab.session.clone());
        }
        let attached: AttachedTarget = self
            .cdp
            .request(
                None,
                Request::AttachToTarget {
                    target_id: tab,
                    flatten: true,
                },
            )
            .await
            .with_context(|| format!("attach to Chromium tab {tab:?}"))?;
        self.cdp
            .ack(Some(&attached.session_id), Request::EnablePage)
            .await?;
        self.tabs.insert(
            tab.to_owned(),
            Tab {
                session: attached.session_id.clone(),
                frames: HashMap::new(),
            },
        );
        Ok(attached.session_id)
    }

    fn forget_tab(&mut self, tab: &str) {
        if let Some(tab) = self.tabs.remove(tab) {
            self.cdp.forget_session(&tab.session);
        }
        self.references.forget_tab(tab);
    }

    fn prune_closed_tabs(&mut self, live: &[TargetInfo]) {
        let closed: Vec<_> = self
            .tabs
            .keys()
            .filter(|tab| !live.iter().any(|info| &info.id == *tab))
            .cloned()
            .collect();
        for tab in closed {
            self.forget_tab(&tab);
        }
    }

    async fn frame_catalog(&mut self, tab: &str) -> Result<frames::Catalog> {
        let session = self.tab_session(tab).await?;
        ensure!(
            self.cdp.dialog(&session).is_none(),
            "browser tab has an open JavaScript dialog"
        );
        let targets: Targets = self.cdp.request(None, Request::GetTargets).await?;
        self.prune_closed_tabs(&targets.target_infos);
        let tab = self.tabs.get_mut(tab).context("browser tab closed")?;
        tab.frames
            .retain(|id, _| targets.target_infos.iter().any(|target| &target.id == id));
        frames::Catalog::read(
            &mut self.cdp,
            &session,
            &targets.target_infos,
            &mut tab.frames,
        )
        .await
    }

    async fn element_action(
        &mut self,
        tab: &str,
        selector: Option<&str>,
        reference: Option<&str>,
        action: page::Action<'_>,
    ) -> Result<Value> {
        let target = match (selector, reference) {
            (Some(selector), None) => page::TargetElement::Selector(selector),
            (None, Some(reference)) => {
                page::TargetElement::Reference(self.references.resolve(tab, reference)?)
            }
            _ => anyhow::bail!("provide exactly one browser CSS selector or element reference"),
        };
        let catalog = self.frame_catalog(tab).await?;
        page::act(&mut self.cdp, &catalog, tab, target, action).await
    }

    async fn handle_dialog(
        &mut self,
        tab: &str,
        id: &str,
        accept: bool,
        text: Option<&str>,
    ) -> Result<Value> {
        let session = self.tab_session(tab).await?;
        let dialog = self
            .cdp
            .dialog(&session)
            .filter(|dialog| dialog.id == id)
            .context("stale browser dialog; inspect the tab again")?;
        if let Some(text) = text {
            ensure!(
                dialog.opening.kind == "prompt",
                "only a prompt accepts dialog text"
            );
            ensure!(
                text.len() <= 128 << 10,
                "browser prompt text exceeds 128 KiB"
            );
        }
        self.cdp
            .ack(
                Some(&session),
                Request::HandleDialog {
                    accept,
                    prompt_text: text,
                },
            )
            .await?;
        Ok(json!({ "tab": tab, "id": id, "accepted": accept }))
    }

    async fn on_tab(&mut self, tab: &str, op: page::Operation<'_>) -> Result<Value> {
        let session = self.tab_session(tab).await?;
        ensure!(
            self.cdp.dialog(&session).is_none(),
            "browser tab has an open JavaScript dialog"
        );
        page::execute(&mut self.cdp, &session, tab, op).await
    }

    fn kill_group(&self) {
        if let Some(pid) = self
            .child
            .id()
            .and_then(|id| libc::pid_t::try_from(id).ok())
        {
            // SAFETY: process_group(0) made this child the group leader. The
            // Child still owns the unreaped PID, so it cannot have been reused.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.kill_group();
    }
}

#[derive(Deserialize)]
struct BrowserVersion {
    product: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Targets {
    target_infos: Vec<TargetInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    target_info: TargetInfo,
}

#[derive(Deserialize)]
struct TargetInfo {
    #[serde(rename = "targetId")]
    id: String,
    #[serde(rename = "type")]
    kind: String,
    url: String,
    title: String,
    #[serde(rename = "parentFrameId")]
    parent_frame_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatedTarget {
    target_id: String,
}

#[derive(Deserialize)]
struct ClosedTarget {
    success: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachedTarget {
    session_id: String,
}
