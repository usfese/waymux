// SPDX-License-Identifier: Apache-2.0

use anyhow::{ensure, Context, Result};
use waymux_protocol::WindowInfo;
use zbus::fdo::{DBusProxy, Error as BusError};
use zbus::names::BusName;
use zbus::proxy::{Builder, CacheProperties};
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, Proxy};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const ACTION: &str = "org.a11y.atspi.Action";
const TEXT: &str = "org.a11y.atspi.Text";
const EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const NULL: &str = "/org/a11y/atspi/null";
const MAX_TOPLEVELS: usize = 128;
const MAX_ACTIONS: i32 = 16;
const STATE_DEFUNCT: u32 = 1 << 6;
const STATE_ENABLED: u32 = 1 << 8;
pub(super) const MAX_FIELD_BYTES: usize = 4096;
pub(super) const MAX_TEXT_CHARS: i32 = 4096;

type ObjectRef = (String, OwnedObjectPath);

pub(super) struct Atspi(Connection);

pub(super) struct WindowRoot {
    pub(super) name: String,
    pub(super) path: OwnedObjectPath,
}

impl Atspi {
    pub(super) fn new(connection: Connection) -> Self {
        Self(connection)
    }

    pub(super) async fn check_registry(&self) -> Result<()> {
        child_count(&self.accessible(REGISTRY, ROOT).await?).await?;
        Ok(())
    }

    pub(super) async fn claim_window(
        &self,
        window: &WindowInfo,
        multiple: bool,
    ) -> Result<WindowRoot> {
        ensure!(
            window.pid > 0,
            "the compositor has no process ID for window {}",
            window.id
        );
        let bus = DBusProxy::builder(&self.0)
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let registry = self.accessible(REGISTRY, ROOT).await?;
        let count = child_count(&registry).await?;
        ensure!(
            count <= MAX_TOPLEVELS,
            "too many applications on the accessibility bus"
        );

        let mut app = None;
        for i in 0..count {
            let (name, path) = child_at(&registry, i).await?;
            if !name.starts_with(':') || path.as_str() != ROOT {
                continue;
            }
            let pid = match bus
                .get_connection_unix_process_id(BusName::try_from(name.as_str())?)
                .await
            {
                Ok(pid) => pid,
                Err(BusError::NameHasNoOwner(_)) => continue, // The application disconnected.
                Err(err) => return Err(err.into()),
            };
            if pid == window.pid as u32 {
                ensure!(
                    app.is_none(),
                    "ambiguous AT-SPI application for window {}",
                    window.id
                );
                app = Some(name);
            }
        }
        let name = app.with_context(|| {
            format!(
                "no AT-SPI application for window {} (PID {})",
                window.id, window.pid
            )
        })?;
        let application = self.accessible(&name, ROOT).await?;
        let count = child_count(&application).await?;
        ensure!(
            count <= MAX_TOPLEVELS,
            "too many top-level AT-SPI objects for window {}",
            window.id
        );

        let mut matched = None;
        for i in 0..count {
            let (owner, path) = child_at(&application, i).await?;
            ensure!(
                is_local_child(&name, &owner, &path),
                "AT-SPI top-level object is not owned by the window application"
            );
            if count > 1 || multiple {
                let child = self.accessible(&name, path.as_str()).await?;
                let title: String = child.get_property("Name").await?;
                if window.title.is_empty() || title != window.title {
                    continue;
                }
            }
            ensure!(
                matched.is_none(),
                "ambiguous AT-SPI window title for window {}",
                window.id
            );
            matched = Some(path);
        }
        drop(application);
        let path = matched
            .with_context(|| format!("no AT-SPI top-level object for window {}", window.id))?;
        Ok(WindowRoot { name, path })
    }

    pub(super) async fn accessible<'a>(&self, name: &'a str, path: &'a str) -> Result<Proxy<'a>> {
        proxy(&self.0, name, path, ACCESSIBLE).await
    }

    pub(super) async fn invoke(&self, node: &Proxy<'_>, action: Option<&str>) -> Result<()> {
        let (enabled, interfaces) = tokio::try_join!(enabled(node), interfaces(node))?;
        ensure!(enabled, "cannot invoke a disabled accessibility element");
        ensure!(
            interfaces.iter().any(|i| i == ACTION),
            "element has no native actions"
        );
        let action_proxy = self.on_interface(node, ACTION).await?;
        let count = action_count(&action_proxy).await?;
        ensure!(count > 0, "element has no native actions");
        let index = if let Some(action) = action {
            let mut matched = None;
            for i in 0..count {
                let name: String = action_proxy.call("GetName", &(i,)).await?;
                if name == action {
                    ensure!(matched.is_none(), "ambiguous native action name");
                    matched = Some(i);
                }
            }
            matched.context("native action not found")?
        } else {
            0 // AT-SPI designates the first action as the default.
        };
        let performed: bool = action_proxy.call("DoAction", &(index,)).await?;
        ensure!(performed, "application rejected the native action");
        Ok(())
    }

    pub(super) async fn set_text(&self, node: &Proxy<'_>, value: &str) -> Result<()> {
        let (enabled, interfaces) = tokio::try_join!(enabled(node), interfaces(node))?;
        ensure!(
            enabled,
            "cannot set text on a disabled accessibility element"
        );
        ensure!(
            interfaces.iter().any(|i| i == EDITABLE_TEXT),
            "element has no EditableText interface"
        );
        ensure!(
            interfaces.iter().any(|i| i == TEXT),
            "element has no Text interface for verification"
        );
        let editable = self.on_interface(node, EDITABLE_TEXT).await?;
        let changed: bool = editable.call("SetTextContents", &(value,)).await?;
        ensure!(changed, "application rejected the new text");
        let actual = self.read_text(node, &interfaces).await?;
        ensure!(
            actual.as_deref() == Some(value),
            "element text did not match after SetTextContents"
        );
        Ok(())
    }

    pub(super) async fn read_text(
        &self,
        node: &Proxy<'_>,
        interfaces: &[String],
    ) -> Result<Option<String>> {
        if !interfaces.iter().any(|i| i == TEXT) {
            return Ok(None);
        }
        let text = self.on_interface(node, TEXT).await?;
        let count: i32 = text.get_property("CharacterCount").await?;
        // Never return a prefix that a caller might mistake for the full value.
        if !(0..=MAX_TEXT_CHARS).contains(&count) {
            return Ok(None);
        }
        if count == 0 {
            return Ok(Some(String::new()));
        }
        let value: String = text.call("GetText", &(0i32, count)).await?;
        ensure!(
            value.len() <= MAX_TEXT_CHARS as usize * 4,
            "AT-SPI text exceeded the requested range"
        );
        Ok(Some(value))
    }

    pub(super) async fn actions(
        &self,
        node: &Proxy<'_>,
        interfaces: &[String],
    ) -> Result<Vec<String>> {
        if !interfaces.iter().any(|i| i == ACTION) {
            return Ok(Vec::new());
        }
        let actions = self.on_interface(node, ACTION).await?;
        let count = action_count(&actions).await?;
        let mut names = Vec::with_capacity(count as usize);
        for index in 0..count {
            let name: String = actions.call("GetName", &(index,)).await?;
            ensure!(
                name.len() <= MAX_FIELD_BYTES,
                "AT-SPI action name exceeds the size limit"
            );
            names.push(name);
        }
        Ok(names)
    }

    async fn on_interface<'a>(
        &self,
        node: &'a Proxy<'_>,
        interface: &'static str,
    ) -> Result<Proxy<'a>> {
        proxy(
            &self.0,
            node.destination().as_str(),
            node.path().as_str(),
            interface,
        )
        .await
    }
}

pub(super) async fn proxy<'a>(
    conn: &Connection,
    name: &'a str,
    path: &'a str,
    iface: &'static str,
) -> Result<Proxy<'a>> {
    Ok(Builder::new(conn)
        .destination(name)?
        .path(path)?
        .interface(iface)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?)
}

pub(super) async fn child_count(node: &Proxy<'_>) -> Result<usize> {
    let count: i32 = node.get_property("ChildCount").await?;
    count.try_into().context("invalid AT-SPI child count")
}

pub(super) async fn child_at(node: &Proxy<'_>, index: usize) -> Result<ObjectRef> {
    Ok(node
        .call("GetChildAtIndex", &(i32::try_from(index)?,))
        .await?)
}

pub(super) fn is_local_child(name: &str, owner: &str, path: &OwnedObjectPath) -> bool {
    name == owner && path.as_str() != NULL && path.as_str() != ROOT
}

pub(super) async fn enabled(node: &Proxy<'_>) -> Result<bool> {
    let state: Vec<u32> = node.call("GetState", &()).await?;
    let bits = state.first().context("empty AT-SPI state set")?;
    ensure!(bits & STATE_DEFUNCT == 0, "AT-SPI element is defunct");
    Ok(bits & STATE_ENABLED != 0)
}

pub(super) async fn interfaces(node: &Proxy<'_>) -> Result<Vec<String>> {
    Ok(node.call("GetInterfaces", &()).await?)
}

async fn action_count(node: &Proxy<'_>) -> Result<i32> {
    let count: i32 = node.get_property("NActions").await?;
    ensure!(
        (0..=MAX_ACTIONS).contains(&count),
        "AT-SPI action count exceeds the limit"
    );
    Ok(count)
}
