// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::cdp::{Cdp, Request};
use super::{AttachedTarget, TargetInfo};

const MAX_FRAMES: usize = 128;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TreeReply {
    frame_tree: Tree,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tree {
    frame: Frame,
    #[serde(default)]
    child_frames: Vec<Tree>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(super) struct Frame {
    pub(super) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    #[serde(skip_serializing)]
    pub(super) loader_id: String,
    url: String,
    #[serde(skip)]
    route: usize,
}

pub(super) struct Catalog {
    frames: Vec<Frame>,
    sessions: Vec<String>,
}

impl Catalog {
    pub(super) async fn read(
        cdp: &mut Cdp,
        session: &str,
        targets: &[TargetInfo],
        attached: &mut HashMap<String, String>,
    ) -> Result<Self> {
        let root: TreeReply = cdp.request(Some(session), Request::GetFrameTree).await?;
        let mut catalog = Self {
            frames: Vec::new(),
            sessions: vec![session.to_owned()],
        };
        catalog.add_tree(root.frame_tree, None, 0)?;
        let mut index = 0;
        while index < catalog.frames.len() {
            // An out-of-process frame has its own CDP target. Only follow edges
            // from frames proved to belong to the requested tab, never a URL match.
            let parent = catalog.frames[index].id.clone();
            for target in targets.iter().filter(|target| {
                target.kind == "iframe" && target.parent_frame_id.as_deref() == Some(&parent)
            }) {
                if catalog.find(&target.id).is_some() {
                    continue;
                }
                let session = if let Some(session) = attached.get(&target.id) {
                    session.clone()
                } else {
                    let reply: AttachedTarget = cdp
                        .request(
                            None,
                            Request::AttachToTarget {
                                target_id: &target.id,
                                flatten: true,
                            },
                        )
                        .await?;
                    attached.insert(target.id.clone(), reply.session_id.clone());
                    reply.session_id
                };
                let child: TreeReply = cdp.request(Some(&session), Request::GetFrameTree).await?;
                ensure!(
                    child.frame_tree.frame.id == target.id,
                    "Chromium iframe changed while resolving it"
                );
                let route = catalog.sessions.len();
                catalog.sessions.push(session);
                catalog.add_tree(child.frame_tree, Some(&parent), route)?;
            }
            index += 1;
        }
        Ok(catalog)
    }

    fn add_tree(&mut self, mut tree: Tree, parent: Option<&str>, route: usize) -> Result<()> {
        ensure!(
            self.frames.len() < MAX_FRAMES,
            "browser tab has more than {MAX_FRAMES} frames"
        );
        tree.frame.route = route;
        tree.frame.parent = parent.map(str::to_owned);
        let id = tree.frame.id.clone();
        self.frames.push(tree.frame);
        for child in tree.child_frames {
            self.add_tree(child, Some(&id), route)?;
        }
        Ok(())
    }

    fn find(&self, id: &str) -> Option<&Frame> {
        self.frames.iter().find(|frame| frame.id == id)
    }

    pub(super) fn select(&self, id: Option<&str>) -> Result<&Frame> {
        match id {
            Some(id) => self
                .find(id)
                .context("browser frame not found in the requested tab"),
            None => self
                .frames
                .first()
                .context("Chromium returned no main frame"),
        }
    }

    pub(super) fn session(&self, frame: &Frame) -> &str {
        &self.sessions[frame.route]
    }

    pub(super) fn root_session(&self) -> &str {
        &self.sessions[0]
    }

    pub(super) fn is_target_root(&self, frame: &Frame) -> bool {
        frame
            .parent
            .as_deref()
            .and_then(|id| self.find(id))
            .is_none_or(|parent| parent.route != frame.route)
    }

    /// Renderer boundaries, in order from the selected frame up to the top-level document.
    pub(super) fn crossings<'a>(&'a self, mut frame: &'a Frame) -> Vec<(&'a Frame, &'a str)> {
        let mut crossings = Vec::new();
        while let Some(parent) = frame.parent.as_deref().and_then(|id| self.find(id)) {
            if parent.route != frame.route {
                crossings.push((frame, self.session(parent)));
            }
            frame = parent;
        }
        crossings
    }

    pub(super) fn listing(&self, tab: &str) -> Value {
        json!({"tab": tab, "frames": self.frames})
    }
}
