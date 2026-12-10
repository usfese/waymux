// SPDX-License-Identifier: Apache-2.0

//! Native automation against the AT-SPI bus owned by one Waymux session.

mod atspi;
mod bus;

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use waymux_protocol::{AccessNode, AccessResult, AccessStep, ElementSelector, WindowInfo};
use zbus::zvariant::OwnedObjectPath;
use zbus::Proxy;

use atspi::{child_at, child_count, enabled, interfaces, is_local_child, Atspi, WindowRoot};
use atspi::{MAX_FIELD_BYTES, MAX_TEXT_CHARS};
pub(crate) use bus::Bus;

const MAX_DEPTH: u16 = 32;
const MAX_NODES: usize = 128;
const MAX_STEPS: usize = 32;
const MAX_WAIT_MS: u32 = 10_000;
const POLL_INTERVAL: Duration = Duration::from_millis(50);

struct Node {
    path: OwnedObjectPath,
    role: String,
    name: String,
    depth: u16,
}

struct Tree {
    nodes: Vec<Node>,
    truncated: bool,
}

struct Window<'a> {
    atspi: &'a Atspi,
    root: WindowRoot,
}

pub(crate) async fn run(
    bus: &Bus,
    info: &WindowInfo,
    multiple: bool,
    steps: Option<&[AccessStep]>,
) -> Result<AccessResult> {
    if let Some(steps) = steps {
        ensure!(
            (1..=MAX_STEPS).contains(&steps.len()),
            "accessibility run requires 1 to {MAX_STEPS} steps"
        );
        for (index, step) in steps.iter().enumerate() {
            validate(step)
                .with_context(|| format!("accessibility step {} is invalid", index + 1))?;
        }
    }
    let window = Window {
        atspi: &bus.atspi,
        root: bus.atspi.claim_window(info, multiple).await?,
    };
    if let Some(steps) = steps {
        for (index, step) in steps.iter().enumerate() {
            if let Err(err) = window.execute(step).await {
                // This message is also surfaced by clients that only display
                // the outermost error. Do not include selector/field contents.
                anyhow::bail!("accessibility step {}: {err:#}", index + 1);
            }
        }
    }
    window.snapshot().await
}

fn validate(step: &AccessStep) -> Result<()> {
    let (selector, text, timeout) = match step {
        AccessStep::Invoke { target, action } => {
            if let Some(action) = action {
                validate_field(action)?;
            }
            (target, None, None)
        }
        AccessStep::SetText { target, text } => (target, Some(text.as_str()), None),
        AccessStep::Expect {
            target,
            text,
            timeout_ms,
        } => (target, text.as_deref(), Some(*timeout_ms)),
        AccessStep::WaitAbsent { target, timeout_ms } => (target, None, Some(*timeout_ms)),
    };
    ensure!(
        selector.role.is_some() || selector.name.is_some(),
        "selector requires an exact role or name"
    );
    for field in [selector.role.as_deref(), selector.name.as_deref()]
        .into_iter()
        .flatten()
    {
        validate_field(field)?;
    }
    if let Some(text) = text {
        ensure!(
            text.chars().count() <= MAX_TEXT_CHARS as usize,
            "text exceeds {MAX_TEXT_CHARS} characters"
        );
        ensure!(!text.contains('\0'), "text must not contain a NUL byte");
    }
    if let Some(timeout) = timeout {
        ensure!(
            timeout <= MAX_WAIT_MS,
            "assertion timeout exceeds {MAX_WAIT_MS} ms"
        );
    }
    Ok(())
}

fn validate_field(value: &str) -> Result<()> {
    ensure!(
        !value.trim().is_empty(),
        "selector and action fields must not be blank"
    );
    ensure!(
        value.len() <= MAX_FIELD_BYTES,
        "selector or action field exceeds the size limit"
    );
    ensure!(
        !value.contains('\0'),
        "selector and action fields must not contain a NUL byte"
    );
    Ok(())
}

impl Window<'_> {
    async fn accessible<'a>(&'a self, path: &'a OwnedObjectPath) -> Result<Proxy<'a>> {
        self.atspi.accessible(&self.root.name, path.as_str()).await
    }

    async fn walk(&self) -> Result<Tree> {
        let mut tree = Tree {
            nodes: Vec::new(),
            truncated: false,
        };
        let mut pending = vec![(self.root.path.clone(), 0)];
        let mut visited = HashSet::new();
        while let Some((path, depth)) = pending.pop() {
            if !visited.insert(path.clone()) {
                tree.truncated = true;
                continue;
            }
            let accessible = self.accessible(&path).await?;
            let (mut role, mut name, count): (String, String, _) = tokio::try_join!(
                async { Ok::<_, anyhow::Error>(accessible.call("GetRoleName", &()).await?) },
                async { Ok::<_, anyhow::Error>(accessible.get_property("Name").await?) },
                child_count(&accessible),
            )?;
            tree.truncated |= limit_field(&mut role) | limit_field(&mut name);
            let available = if depth == MAX_DEPTH {
                0
            } else {
                MAX_NODES - tree.nodes.len() - pending.len() - 1
            };
            tree.truncated |= count > available;
            for index in (0..count.min(available)).rev() {
                let (owner, child) = child_at(&accessible, index).await?;
                if is_local_child(&self.root.name, &owner, &child) {
                    pending.push((child, depth + 1));
                } else {
                    // A cross-process plug is not part of the claimed application.
                    tree.truncated = true;
                }
            }
            drop(accessible);
            tree.nodes.push(Node {
                path,
                role,
                name,
                depth,
            });
        }
        Ok(tree)
    }

    async fn snapshot(&self) -> Result<AccessResult> {
        let tree = self.walk().await?;
        let mut nodes = Vec::with_capacity(tree.nodes.len());
        for Node {
            path,
            role,
            name,
            depth,
        } in tree.nodes
        {
            let accessible = self.accessible(&path).await?;
            let (enabled, interfaces) =
                tokio::try_join!(enabled(&accessible), interfaces(&accessible))?;
            let (text, actions) = tokio::try_join!(
                self.atspi.read_text(&accessible, &interfaces),
                self.atspi.actions(&accessible, &interfaces),
            )?;
            nodes.push(AccessNode {
                role,
                name,
                text,
                enabled,
                actions,
                depth,
            });
        }
        Ok(AccessResult {
            nodes,
            truncated: tree.truncated,
        })
    }

    async fn execute(&self, step: &AccessStep) -> Result<()> {
        match step {
            AccessStep::Invoke { target, action } => {
                let path = self.target(target).await?;
                let node = self.accessible(&path).await?;
                self.atspi.invoke(&node, action.as_deref()).await
            }
            AccessStep::SetText { target, text } => {
                let path = self.target(target).await?;
                let node = self.accessible(&path).await?;
                self.atspi.set_text(&node, text).await
            }
            AccessStep::Expect {
                target,
                text,
                timeout_ms,
            } => {
                self.wait(target, Condition::Present(text.as_deref()), *timeout_ms)
                    .await
            }
            AccessStep::WaitAbsent { target, timeout_ms } => {
                self.wait(target, Condition::Absent, *timeout_ms).await
            }
        }
    }

    async fn target(&self, selector: &ElementSelector) -> Result<OwnedObjectPath> {
        let tree = self.walk().await?;
        let entry = tree
            .select(selector)?
            .context("accessibility element not found")?;
        let mut path = entry.path.clone();
        // Confirm a live ancestor chain up to the claimed window immediately
        // before using an object found during the non-atomic tree walk.
        for _ in 0..MAX_DEPTH {
            if path == self.root.path {
                break;
            }
            let node = self.accessible(&path).await?;
            let (owner, parent): (String, OwnedObjectPath) = node.get_property("Parent").await?;
            ensure!(
                is_local_child(&self.root.name, &owner, &parent),
                "AT-SPI element left the selected window"
            );
            path = parent;
        }
        ensure!(
            path == self.root.path,
            "AT-SPI element left the selected window"
        );
        let node = self
            .atspi
            .accessible(&self.root.name, entry.path.as_str())
            .await?;
        if let Some(role) = &selector.role {
            let actual: String = node.call("GetRoleName", &()).await?;
            ensure!(&actual == role, "AT-SPI element role changed during lookup");
        }
        if let Some(name) = &selector.name {
            let actual: String = node.get_property("Name").await?;
            ensure!(&actual == name, "AT-SPI element name changed during lookup");
        }
        Ok(entry.path.clone())
    }

    async fn condition(
        &self,
        selector: &ElementSelector,
        condition: Condition<'_>,
    ) -> Result<bool> {
        let tree = self.walk().await?;
        match (condition, tree.select(selector)?) {
            (Condition::Absent, node) => Ok(node.is_none()),
            (Condition::Present(None), node) => Ok(node.is_some()),
            (Condition::Present(Some(text)), Some(node)) => {
                let accessible = self.accessible(&node.path).await?;
                let value = self
                    .atspi
                    .read_text(&accessible, &interfaces(&accessible).await?)
                    .await?;
                Ok(value.as_deref() == Some(text))
            }
            (Condition::Present(Some(_)), None) => Ok(false),
        }
    }

    async fn wait(
        &self,
        selector: &ElementSelector,
        condition: Condition<'_>,
        timeout_ms: u32,
    ) -> Result<()> {
        let failure = match condition {
            Condition::Present(_) => "expected accessibility element or text was not observed",
            Condition::Absent => "accessibility element is still present",
        };
        if timeout_ms == 0 {
            ensure!(self.condition(selector, condition).await?, "{failure}");
            return Ok(());
        }
        tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms)), async {
            loop {
                if self.condition(selector, condition).await? {
                    return Ok(());
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .context(failure)?
    }
}

#[derive(Clone, Copy)]
enum Condition<'a> {
    Present(Option<&'a str>),
    Absent,
}

impl Tree {
    fn select(&self, selector: &ElementSelector) -> Result<Option<&Node>> {
        ensure!(
            !self.truncated,
            "cannot select an element in a truncated accessibility tree"
        );
        let mut matches = self.nodes.iter().filter(|node| {
            selector.role.as_ref().is_none_or(|role| *role == node.role)
                && selector.name.as_ref().is_none_or(|name| *name == node.name)
        });
        let first = matches.next();
        ensure!(matches.next().is_none(), "ambiguous accessibility selector");
        Ok(first)
    }
}

fn limit_field(field: &mut String) -> bool {
    if field.len() <= MAX_FIELD_BYTES {
        return false;
    }
    let mut end = MAX_FIELD_BYTES;
    while !field.is_char_boundary(end) {
        end -= 1;
    }
    field.truncate(end);
    true
}
