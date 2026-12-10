// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::cdp::{Cdp, MouseEvent, Request};

const MAX_SNAPSHOT_NODES: usize = 2_000;

pub(super) enum Operation<'a> {
    Navigate(&'a str),
    Snapshot,
    Screenshot,
    Click(&'a str),
    Type {
        selector: &'a str,
        text: &'a str,
    },
    Upload {
        selector: &'a str,
        paths: &'a [String],
    },
}

pub(super) fn check_url(url: &str) -> Result<()> {
    ensure!(url.len() <= 8_192, "browser URL exceeds 8192 bytes");
    ensure!(
        url == "about:blank"
            || url.split_once(':').is_some_and(|(scheme, _)| {
                ["http", "https", "file"]
                    .iter()
                    .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
            }),
        "browser URL must use http, https, file, or about:blank"
    );
    Ok(())
}

pub(super) async fn execute(
    cdp: &mut Cdp,
    session: &str,
    tab: &str,
    op: Operation<'_>,
) -> Result<Value> {
    let session = Some(session);
    match op {
        Operation::Navigate(url) => {
            cdp.ack(session, Request::EnablePage).await?;
            cdp.ack(
                session,
                Request::SetLifecycleEventsEnabled { enabled: true },
            )
            .await?;
            let reply: Navigated = cdp.request(session, Request::Navigate { url }).await?;
            if !reply.is_download {
                if let Some(error) = reply.error_text {
                    bail!("Chromium navigation failed: {error}");
                }
                if let (Some(session), Some(loader)) = (session, reply.loader_id) {
                    cdp.wait_for_document(session, &loader).await?;
                }
            }
            Ok(json!({ "tab": tab, "url": url, "download": reply.is_download }))
        }
        Operation::Snapshot => {
            let tree: AxTree = cdp.request(session, Request::GetAccessibilityTree).await?;
            Ok(snapshot(tab, &tree.nodes))
        }
        Operation::Screenshot => {
            let image: Screenshot = cdp
                .request(
                    session,
                    Request::CaptureScreenshot {
                        format: "png",
                        from_surface: true,
                        capture_beyond_viewport: false,
                    },
                )
                .await?;
            Ok(json!({ "tab": tab, "png_b64": image.data }))
        }
        Operation::Click(selector) => {
            let node_id = find(cdp, session, selector).await?;
            click(cdp, session, node_id)
                .await
                .with_context(|| format!("cannot click browser selector {selector:?}"))?;
            Ok(json!({ "tab": tab, "clicked": true }))
        }
        Operation::Type { selector, text } => {
            ensure!(text.len() <= 128 << 10, "browser text exceeds 128 KiB");
            let node_id = find(cdp, session, selector).await?;
            let tree: AxTree = cdp
                .request(
                    session,
                    Request::GetAccessibilityNode {
                        node_id,
                        fetch_relatives: false,
                    },
                )
                .await?;
            ensure!(
                tree.nodes.first().is_some_and(AxNode::can_type),
                "browser selector {selector:?} is not an enabled editable element"
            );
            cdp.ack(session, Request::BringToFront).await?;
            cdp.ack(session, Request::Focus { node_id })
                .await
                .with_context(|| format!("cannot focus browser selector {selector:?}"))?;
            cdp.ack(session, Request::InsertText { text }).await?;
            Ok(json!({ "tab": tab, "typed": true }))
        }
        Operation::Upload { selector, paths } => {
            let node_id = find(cdp, session, selector).await?;
            let described: Described = cdp
                .request(session, Request::DescribeNode { node_id })
                .await?;
            let node = described.node;
            ensure!(
                node.node_name == "INPUT"
                    && node
                        .attribute("type")
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("file")),
                "browser selector {selector:?} is not a file input"
            );
            ensure!(
                node.attribute("disabled").is_none(),
                "browser selector {selector:?} is disabled"
            );
            ensure!(
                paths.len() <= 1 || node.attribute("multiple").is_some(),
                "file input {selector:?} does not accept multiple files"
            );
            validate_upload_files(paths).await?;
            cdp.ack(
                session,
                Request::SetFileInputFiles {
                    node_id,
                    files: paths,
                },
            )
            .await?;
            Ok(json!({ "tab": tab, "uploaded": paths.len() }))
        }
    }
}

async fn find(cdp: &mut Cdp, session: Option<&str>, selector: &str) -> Result<u32> {
    ensure!(
        !selector.trim().is_empty() && selector.len() <= 4_096,
        "browser CSS selector must have 1 to 4096 bytes"
    );
    let document: Document = cdp
        .request(session, Request::GetDocument { depth: 0 })
        .await?;
    let found: Matches = cdp
        .request(
            session,
            Request::QuerySelectorAll {
                node_id: document.root.node_id,
                selector,
            },
        )
        .await
        .with_context(|| format!("invalid browser CSS selector {selector:?}"))?;
    match found.node_ids.as_slice() {
        [id] => Ok(*id),
        [] => bail!("no element matches browser CSS selector {selector:?}"),
        _ => bail!("multiple elements match browser CSS selector {selector:?}"),
    }
}

async fn click(cdp: &mut Cdp, session: Option<&str>, node_id: u32) -> Result<()> {
    let tree: AxTree = cdp
        .request(
            session,
            Request::GetAccessibilityNode {
                node_id,
                fetch_relatives: false,
            },
        )
        .await?;
    ensure!(
        !tree.nodes.first().is_some_and(|node| node.flag("disabled")),
        "element is disabled"
    );
    cdp.ack(session, Request::BringToFront).await?;
    cdp.ack(session, Request::ScrollIntoView { node_id })
        .await?;
    let quads: ContentQuads = cdp
        .request(session, Request::GetContentQuads { node_id })
        .await?;
    let layout: LayoutMetrics = cdp.request(session, Request::GetLayoutMetrics).await?;
    let mut descendants: Option<Matches> = None;
    for [x0, y0, x1, y1, x2, y2, x3, y3] in quads.quads {
        let x = ((x0 + x1 + x2 + x3) / 4.0).round().clamp(
            0.0,
            (layout.css_layout_viewport.client_width - 1.0).max(0.0),
        ) as i32;
        let y = ((y0 + y1 + y2 + y3) / 4.0).round().clamp(
            0.0,
            (layout.css_layout_viewport.client_height - 1.0).max(0.0),
        ) as i32;
        let hit: Hit = cdp
            .request(session, Request::GetNodeForLocation { x, y })
            .await?;
        let Some(mut hit_id) = hit.node_id else {
            continue;
        };
        if hit_id != node_id {
            // A hit can resolve to a text node inside the intended element.
            let hit_node: Described = cdp
                .request(session, Request::DescribeNode { node_id: hit_id })
                .await?;
            if hit_node.node.node_type == 3 {
                hit_id = hit_node.node.parent_id.unwrap_or(hit_id);
            }
        }
        if hit_id != node_id {
            if descendants.is_none() {
                descendants = Some(
                    cdp.request(
                        session,
                        Request::QuerySelectorAll {
                            node_id,
                            selector: "*",
                        },
                    )
                    .await?,
                );
            }
            if !descendants
                .as_ref()
                .is_some_and(|found| found.node_ids.contains(&hit_id))
            {
                continue;
            }
        }
        for kind in [MouseEvent::MousePressed, MouseEvent::MouseReleased] {
            cdp.ack(
                session,
                Request::DispatchMouseEvent {
                    kind,
                    x,
                    y,
                    button: "left",
                    click_count: 1,
                },
            )
            .await?;
        }
        return Ok(());
    }
    bail!("element is not visible or is obscured")
}

async fn validate_upload_files(paths: &[String]) -> Result<()> {
    ensure!(paths.len() <= 32, "upload accepts at most 32 files");
    for path in paths {
        ensure!(
            path.len() <= 4_096 && Path::new(path).is_absolute(),
            "upload paths must be absolute and at most 4096 bytes"
        );
        ensure!(
            tokio::fs::metadata(path)
                .await
                .with_context(|| format!("cannot read upload file {path:?}"))?
                .is_file(),
            "upload path {path:?} is not a regular file"
        );
    }
    Ok(())
}

fn snapshot(tab: &str, nodes: &[AxNode]) -> Value {
    let index: HashMap<&str, &AxNode> = nodes
        .iter()
        .map(|node| (node.node_id.as_str(), node))
        .collect();
    let mut pending: Vec<_> = nodes
        .iter()
        .rev()
        .filter(|node| {
            node.parent_id
                .as_deref()
                .is_none_or(|id| !index.contains_key(id))
        })
        .map(|node| (node, 0_u16))
        .collect();
    let mut visible = Vec::new();
    let mut truncated = false;
    while let Some((node, depth)) = pending.pop() {
        if !node.ignored {
            if visible.len() == MAX_SNAPSHOT_NODES {
                truncated = true;
                break;
            }
            visible.push(SnapshotNode {
                role: node
                    .role
                    .as_ref()
                    .and_then(AxValue::text)
                    .unwrap_or_default(),
                name: node
                    .name
                    .as_ref()
                    .and_then(AxValue::text)
                    .unwrap_or_default(),
                value: node.value.as_ref().and_then(|value| value.value.as_ref()),
                description: node.description.as_ref().and_then(AxValue::text),
                enabled: !node.flag("disabled"),
                focused: node.flag("focused"),
                checked: node.property("checked"),
                selected: node.property("selected"),
                expanded: node.property("expanded"),
                depth,
            });
        }
        let next_depth = if node.ignored {
            depth
        } else {
            depth.saturating_add(1)
        };
        pending.extend(
            node.child_ids
                .iter()
                .rev()
                .filter_map(|id| index.get(id.as_str()).map(|node| (*node, next_depth))),
        );
    }
    json!({ "tab": tab, "nodes": visible, "truncated": truncated })
}

#[derive(Serialize)]
struct SnapshotNode<'a> {
    role: &'a str,
    name: &'a str,
    value: Option<&'a Value>,
    description: Option<&'a str>,
    enabled: bool,
    focused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    checked: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expanded: Option<&'a Value>,
    depth: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Navigated {
    loader_id: Option<String>,
    error_text: Option<String>,
    #[serde(default)]
    is_download: bool,
}

#[derive(Deserialize)]
struct Screenshot {
    data: String,
}

#[derive(Deserialize)]
struct AxTree {
    nodes: Vec<AxNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AxNode {
    node_id: String,
    parent_id: Option<String>,
    #[serde(default)]
    child_ids: Vec<String>,
    ignored: bool,
    role: Option<AxValue>,
    name: Option<AxValue>,
    value: Option<AxValue>,
    description: Option<AxValue>,
    #[serde(default)]
    properties: Vec<AxProperty>,
}

impl AxNode {
    fn property(&self, key: &str) -> Option<&Value> {
        self.properties
            .iter()
            .find(|prop| prop.name == key)?
            .value
            .value
            .as_ref()
    }

    fn flag(&self, key: &str) -> bool {
        self.property(key)
            .and_then(Value::as_bool)
            .unwrap_or_default()
    }

    fn can_type(&self) -> bool {
        !self.ignored
            && !self.flag("disabled")
            && !self.flag("readonly")
            && self.property("editable").is_some()
    }
}

#[derive(Deserialize)]
struct AxProperty {
    name: String,
    value: AxValue,
}

#[derive(Deserialize)]
struct AxValue {
    value: Option<Value>,
}

impl AxValue {
    fn text(&self) -> Option<&str> {
        self.value.as_ref()?.as_str()
    }
}

#[derive(Deserialize)]
struct Document {
    root: DomNode,
}

#[derive(Deserialize)]
struct Described {
    node: DomNode,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DomNode {
    node_id: u32,
    node_type: u8,
    node_name: String,
    parent_id: Option<u32>,
    #[serde(default)]
    attributes: Vec<String>,
}

impl DomNode {
    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .chunks_exact(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].as_str())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Matches {
    node_ids: Vec<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hit {
    node_id: Option<u32>,
}

#[derive(Deserialize)]
struct ContentQuads {
    quads: Vec<[f64; 8]>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LayoutMetrics {
    css_layout_viewport: LayoutViewport,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LayoutViewport {
    client_width: f64,
    client_height: f64,
}
