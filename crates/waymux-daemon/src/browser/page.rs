// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::cdp::{Cdp, MouseEvent, Request};
use super::frames::{Catalog, Frame};

const MAX_SNAPSHOT_NODES: usize = 2_000;
const MAX_REFERENCE_SNAPSHOTS: usize = 16;
const STALE_REFERENCE: &str = "stale browser element reference; snapshot the tab again";

pub(super) enum Operation<'a> {
    Navigate(&'a str),
    Screenshot,
}

pub(super) enum Action<'a> {
    Click,
    Type(&'a str),
    Upload(&'a [String]),
}

pub(super) enum TargetElement<'a> {
    Selector(&'a str),
    Reference(Element),
}

pub(super) struct Element {
    frame: String,
    loader: String,
    backend_id: u32,
}

#[derive(Default)]
pub(super) struct References {
    serial: u64,
    batches: VecDeque<Batch>,
}

struct Batch {
    tab: String,
    frame: String,
    loader: String,
    ticket: String,
    nodes: HashSet<u32>,
}

impl References {
    pub(super) fn resolve(&self, tab: &str, reference: &str) -> Result<Element> {
        let (ticket, backend_id) = reference.rsplit_once(':').context(STALE_REFERENCE)?;
        let backend_id = backend_id.parse().context(STALE_REFERENCE)?;
        let batch = self
            .batches
            .iter()
            .find(|batch| {
                batch.tab == tab && batch.ticket == ticket && batch.nodes.contains(&backend_id)
            })
            .context(STALE_REFERENCE)?;
        Ok(Element {
            frame: batch.frame.clone(),
            loader: batch.loader.clone(),
            backend_id,
        })
    }

    pub(super) fn forget_tab(&mut self, tab: &str) {
        self.batches.retain(|batch| batch.tab != tab);
    }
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
    }
}

pub(super) async fn read_snapshot(
    cdp: &mut Cdp,
    catalog: &Catalog,
    references: &mut References,
    tab: &str,
    frame: Option<&str>,
) -> Result<Value> {
    let frame = catalog.select(frame)?;
    let session = Some(catalog.session(frame));
    let tree: AxTree = cdp
        .request(
            session,
            Request::GetAccessibilityTree {
                frame_id: &frame.id,
            },
        )
        .await?;
    let file_inputs = file_inputs(cdp, catalog, frame).await?;
    references.serial += 1;
    let mut batch = Batch {
        tab: tab.to_owned(),
        frame: frame.id.clone(),
        loader: frame.loader_id.clone(),
        ticket: format!("{}:{}", frame.id, references.serial),
        nodes: HashSet::new(),
    };
    let result = snapshot(tab, &tree.nodes, &file_inputs, &mut batch);
    if !batch.nodes.is_empty() {
        if references.batches.len() == MAX_REFERENCE_SNAPSHOTS {
            references.batches.pop_front();
        }
        references.batches.push_back(batch);
    }
    Ok(result)
}

async fn file_inputs(cdp: &mut Cdp, catalog: &Catalog, frame: &Frame) -> Result<HashSet<u32>> {
    let session = Some(catalog.session(frame));
    let document: Document = cdp
        .request(session, Request::GetDocument { depth: 0 })
        .await?;
    let node_id = if catalog.is_target_root(frame) {
        document.root.node_id
    } else {
        let owner: Backend = cdp
            .request(
                session,
                Request::GetFrameOwner {
                    frame_id: &frame.id,
                },
            )
            .await?;
        let described: Described = cdp
            .request(
                session,
                Request::DescribeBackendNode {
                    backend_node_id: owner.backend_node_id,
                    depth: 1,
                },
            )
            .await?;
        let document = described
            .node
            .content_document
            .context("Chromium iframe has no active document")?;
        push_backend(cdp, session, document.backend_node_id).await?
    };
    let matches: Matches = cdp
        .request(
            session,
            Request::QuerySelectorAll {
                node_id,
                selector: "input[type=file]:not(:disabled)",
            },
        )
        .await?;
    let mut files = HashSet::new();
    for node_id in matches.node_ids.into_iter().take(MAX_SNAPSHOT_NODES) {
        let described: Described = cdp
            .request(session, Request::DescribeNode { node_id })
            .await?;
        files.insert(described.node.backend_node_id);
    }
    Ok(files)
}

pub(super) async fn act(
    cdp: &mut Cdp,
    catalog: &Catalog,
    tab: &str,
    target: TargetElement<'_>,
    action: Action<'_>,
) -> Result<Value> {
    let (frame, node_id, label, ax_node) = match target {
        TargetElement::Selector(selector) => {
            let frame = catalog.select(None)?;
            (
                frame,
                find(cdp, Some(catalog.session(frame)), selector).await?,
                format!("selector {selector:?}"),
                None,
            )
        }
        TargetElement::Reference(element) => {
            let frame = catalog
                .select(Some(&element.frame))
                .context(STALE_REFERENCE)?;
            ensure!(frame.loader_id == element.loader, STALE_REFERENCE);
            let session = Some(catalog.session(frame));
            let ax_node = reference_ax_node(cdp, session, frame, element.backend_id).await?;
            let _: Document = cdp
                .request(session, Request::GetDocument { depth: 0 })
                .await?;
            let node_id = push_backend(cdp, session, element.backend_id)
                .await
                .context(STALE_REFERENCE)?;
            (
                frame,
                node_id,
                "element reference".to_owned(),
                Some(ax_node),
            )
        }
    };
    let session = Some(catalog.session(frame));
    match action {
        Action::Click => {
            click(cdp, catalog, frame, node_id, ax_node)
                .await
                .with_context(|| format!("cannot click browser {label}"))?;
            Ok(json!({ "tab": tab, "clicked": true }))
        }
        Action::Type(text) => {
            ensure!(text.len() <= 128 << 10, "browser text exceeds 128 KiB");
            let ax_node = action_ax_node(cdp, session, node_id, ax_node).await?;
            ensure!(
                ax_node.as_ref().is_some_and(AxNode::can_type),
                "browser {label} is not an enabled editable element"
            );
            let root = Some(catalog.root_session());
            cdp.ack(root, Request::BringToFront).await?;
            cdp.ack(session, Request::Focus { node_id })
                .await
                .with_context(|| format!("cannot focus browser {label}"))?;
            cdp.ack(root, Request::InsertText { text }).await?;
            Ok(json!({ "tab": tab, "typed": true }))
        }
        Action::Upload(paths) => {
            let described: Described = cdp
                .request(session, Request::DescribeNode { node_id })
                .await?;
            let node = described.node;
            ensure!(
                node.node_name == "INPUT"
                    && node
                        .attribute("type")
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("file")),
                "browser {label} is not a file input"
            );
            ensure!(
                node.attribute("disabled").is_none(),
                "browser {label} is disabled"
            );
            ensure!(
                paths.len() <= 1 || node.attribute("multiple").is_some(),
                "file input {label} does not accept multiple files"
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

async fn reference_ax_node(
    cdp: &mut Cdp,
    session: Option<&str>,
    frame: &Frame,
    backend_node_id: u32,
) -> Result<AxNode> {
    // Same-process frames share a CDP session, and an adopted node keeps its
    // backend ID. Chromium returns the target first and the frame root last.
    let mut tree: AxTree = cdp
        .request(
            session,
            Request::GetAccessibilityBackendNode {
                backend_node_id,
                fetch_relatives: true,
            },
        )
        .await
        .context(STALE_REFERENCE)?;
    ensure!(
        tree.nodes.first().is_some_and(|node| {
            !node.ignored && node.backend_dom_node_id == Some(backend_node_id)
        }) && tree.nodes.last().and_then(|node| node.frame_id.as_deref()) == Some(&frame.id),
        STALE_REFERENCE
    );
    Ok(tree.nodes.swap_remove(0))
}

async fn action_ax_node(
    cdp: &mut Cdp,
    session: Option<&str>,
    node_id: u32,
    ax_node: Option<AxNode>,
) -> Result<Option<AxNode>> {
    if ax_node.is_some() {
        return Ok(ax_node);
    }
    let tree: AxTree = cdp
        .request(
            session,
            Request::GetAccessibilityNode {
                node_id,
                fetch_relatives: false,
            },
        )
        .await?;
    Ok(tree.nodes.into_iter().next())
}

async fn push_backend(cdp: &mut Cdp, session: Option<&str>, backend_node_id: u32) -> Result<u32> {
    let reply: Matches = cdp
        .request(
            session,
            Request::PushBackendNodes {
                backend_node_ids: &[backend_node_id],
            },
        )
        .await?;
    reply
        .node_ids
        .first()
        .copied()
        .filter(|id| *id != 0)
        .context("Chromium node is no longer available")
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

async fn click(
    cdp: &mut Cdp,
    catalog: &Catalog,
    frame: &Frame,
    node_id: u32,
    ax_node: Option<AxNode>,
) -> Result<()> {
    let session = Some(catalog.session(frame));
    let root = catalog.root_session();
    let ax_node = action_ax_node(cdp, session, node_id, ax_node).await?;
    ensure!(
        !ax_node.is_some_and(|node| node.flag("disabled")),
        "element is disabled"
    );
    cdp.ack(Some(root), Request::BringToFront).await?;

    let crossings = catalog.crossings(frame);
    let mut owners = Vec::with_capacity(crossings.len());
    for (child, parent_session) in crossings.into_iter().rev() {
        let parent = Some(parent_session);
        let _: Document = cdp
            .request(parent, Request::GetDocument { depth: 0 })
            .await?;
        let owner: Backend = cdp
            .request(
                parent,
                Request::GetFrameOwner {
                    frame_id: &child.id,
                },
            )
            .await?;
        let owner_id = push_backend(cdp, parent, owner.backend_node_id).await?;
        cdp.ack(parent, Request::ScrollIntoView { node_id: owner_id })
            .await?;
        owners.push((parent_session, owner.backend_node_id));
    }
    cdp.ack(session, Request::ScrollIntoView { node_id })
        .await?;
    let quads: ContentQuads = cdp
        .request(session, Request::GetContentQuads { node_id })
        .await?;
    let layout: LayoutMetrics = cdp.request(session, Request::GetLayoutMetrics).await?;
    let viewport = layout.css_layout_viewport;
    let mut descendants: Option<Matches> = None;
    for [x0, y0, x1, y1, x2, y2, x3, y3] in quads.quads {
        let mut x = (x0 + x1 + x2 + x3) / 4.0;
        let mut y = (y0 + y1 + y2 + y3) / 4.0;
        if !viewport.contains(x, y) {
            continue;
        }
        let hit = hit_at(cdp, session, &viewport, x, y).await?;
        let Some(mut hit_id) = hit.node_id.filter(|_| hit.frame_id == frame.id) else {
            continue;
        };
        if hit_id != node_id {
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
        let mut visible = true;
        for &(parent_session, owner) in owners.iter().rev() {
            let parent = Some(parent_session);
            let layout: LayoutMetrics = cdp.request(parent, Request::GetLayoutMetrics).await?;
            let model: BoxReply = cdp
                .request(
                    parent,
                    Request::GetBoxModel {
                        backend_node_id: owner,
                    },
                )
                .await?;
            let [left, top, right, tr_y, br_x, bottom, bl_x, bl_y] = model.model.content;
            let [bl, bt, br, _, _, bb, _, _] = model.model.border;
            ensure!(
                (tr_y - top).abs() < 0.5
                    && (br_x - right).abs() < 0.5
                    && (bl_x - left).abs() < 0.5
                    && (bl_y - bottom).abs() < 0.5
                    && ((br - bl) - model.model.width).abs() <= 1.0
                    && ((bb - bt) - model.model.height).abs() <= 1.0
                    && right > left
                    && bottom > top,
                "transformed Chromium iframe cannot be clicked safely"
            );
            if x >= right - left || y >= bottom - top {
                visible = false;
                break;
            }
            x += left;
            y += top;
            if !layout.css_layout_viewport.contains(x, y)
                || hit_at(cdp, parent, &layout.css_layout_viewport, x, y)
                    .await?
                    .backend_node_id
                    != owner
            {
                visible = false;
                break;
            }
        }
        if !visible {
            continue;
        }
        let event = |kind| Request::DispatchMouseEvent {
            kind,
            x: x.round() as i32,
            y: y.round() as i32,
            button: "left",
            click_count: 1,
        };
        cdp.ack(Some(root), event(MouseEvent::MousePressed)).await?;
        cdp.release(root, event(MouseEvent::MouseReleased)).await?;
        return Ok(());
    }
    bail!("element is not visible or is obscured")
}

async fn hit_at(
    cdp: &mut Cdp,
    session: Option<&str>,
    viewport: &LayoutViewport,
    x: f64,
    y: f64,
) -> Result<Hit> {
    cdp.request(
        session,
        Request::GetNodeForLocation {
            x: (x + viewport.page_x).round() as i32,
            y: (y + viewport.page_y).round() as i32,
        },
    )
    .await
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

fn snapshot(tab: &str, nodes: &[AxNode], files: &HashSet<u32>, batch: &mut Batch) -> Value {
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
            let role = node
                .role
                .as_ref()
                .and_then(AxValue::text)
                .unwrap_or_default();
            let mut actions = Vec::new();
            let reference = node.backend_dom_node_id.and_then(|id| {
                if !node.flag("disabled") {
                    if files.contains(&id) {
                        actions.push("upload");
                    }
                    if node.can_type() {
                        actions.push("type");
                    }
                    if matches!(
                        role,
                        "button"
                            | "link"
                            | "checkbox"
                            | "radio"
                            | "switch"
                            | "tab"
                            | "menuitem"
                            | "menuitemcheckbox"
                            | "menuitemradio"
                            | "option"
                            | "combobox"
                            | "DisclosureTriangle"
                            | "togglebutton"
                    ) {
                        actions.push("click");
                    }
                }
                if actions.is_empty() {
                    return None;
                }
                batch.nodes.insert(id);
                Some(format!("{}:{id}", batch.ticket))
            });
            visible.push(SnapshotNode {
                role,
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
                actions,
                reference,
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
    json!({ "tab": tab, "frame": batch.frame, "nodes": visible, "truncated": truncated })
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    actions: Vec<&'static str>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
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
    #[serde(rename = "backendDOMNodeId")]
    backend_dom_node_id: Option<u32>,
    parent_id: Option<String>,
    frame_id: Option<String>,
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
    backend_node_id: u32,
    content_document: Option<Box<DomNode>>,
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
    backend_node_id: u32,
    frame_id: String,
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
    page_x: f64,
    page_y: f64,
    client_width: f64,
    client_height: f64,
}

impl LayoutViewport {
    fn contains(&self, x: f64, y: f64) -> bool {
        x >= 0.0 && y >= 0.0 && x.round() < self.client_width && y.round() < self.client_height
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Backend {
    backend_node_id: u32,
}

#[derive(Deserialize)]
struct BoxReply {
    model: BoxModel,
}

#[derive(Deserialize)]
struct BoxModel {
    content: [f64; 8],
    border: [f64; 8],
    width: f64,
    height: f64,
}
