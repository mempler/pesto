//! Translate editor locations once at the DAP boundary. Bazel uses 1-based
//! positions and acknowledges the whole breakpoint set, never individual lines.
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use pesto_bazel::debug_client::StarlarkDebugClient;
use pesto_bazel::starlark_debugging::Breakpoint;
use pesto_bazel::starlark_debugging::Location;
use pesto_bazel::starlark_debugging::breakpoint;
use serde_json::Value;
use serde_json::json;
use url::Url;

use crate::dap::protocol::PathMapping;

#[derive(Default)]
pub(super) struct Sources {
    uri: bool,
    line_offset: u32,
    column_offset: u32,
    next_id: i64,
    cwd: Option<PathBuf>,
    mappings: Vec<PathMapping>,
    files: BTreeMap<PathBuf, FileBreakpoints>,
}

struct FileBreakpoints {
    local: PathBuf,
    aliases: Vec<String>,
    points: Vec<Point>,
}

struct Point {
    id: i64,
    line: u32,
    condition: String,
    verified: bool,
}

impl FileBreakpoints {
    fn requests(&self) -> impl Iterator<Item = Breakpoint> {
        self.points.iter().flat_map(|point| {
            self.aliases.iter().map(move |path| Breakpoint {
                condition: Some(breakpoint::Condition::Location(Location {
                    path: path.clone(),
                    line_number: point.line,
                    column_number: 0,
                })),
                expression: point.condition.clone(),
            })
        })
    }
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

fn portable(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn suffix<'a>(remote: &'a str, root: &str) -> Option<&'a str> {
    let tail = remote.strip_prefix(root.trim_end_matches('/'))?;
    if tail.is_empty() {
        Some("")
    } else {
        tail.strip_prefix('/')
    }
}

impl Sources {
    pub(super) fn initialize(&mut self, args: &Value) {
        self.uri = args["pathFormat"] == "uri";
        self.line_offset = u32::from(args["linesStartAt1"] == false);
        self.column_offset = u32::from(args["columnsStartAt1"] == false);
    }

    pub(super) fn configure(
        &mut self,
        cwd: Option<PathBuf>,
        mut mappings: Vec<PathMapping>,
    ) -> Result<()> {
        for entry in &mut mappings {
            ensure!(
                entry.local_root.is_absolute() && !entry.remote_root.is_empty(),
                "pathMappings require an absolute localRoot and a nonempty remoteRoot"
            );
            entry.remote_root = entry.remote_root.replace('\\', "/");
        }
        self.files.clear();
        self.cwd = cwd;
        self.mappings = mappings;
        Ok(())
    }

    pub(super) fn line(&self, n: u32) -> u32 {
        n.saturating_sub(self.line_offset)
    }

    pub(super) fn column(&self, n: u32) -> u32 {
        n.saturating_sub(self.column_offset)
    }

    fn local(&self, path: &str) -> PathBuf {
        let path = path.replace('\\', "/");
        if let Some(file) = self.files.values().find(|f| f.aliases.contains(&path)) {
            return file.local.clone();
        }
        if let Some((entry, tail)) = self
            .mappings
            .iter()
            .filter_map(|entry| Some((entry, suffix(&path, &entry.remote_root)?)))
            .max_by_key(|(entry, _)| entry.remote_root.len())
        {
            return entry.local_root.join(tail);
        }
        self.cwd
            .as_ref()
            .map_or_else(|| PathBuf::from(&path), |cwd| cwd.join(&path))
    }

    pub(super) fn source(&self, path: &str) -> Value {
        let local = self.local(path);
        let path = if self.uri {
            Url::from_file_path(&local).ok().map(String::from)
        } else {
            None
        };
        json!({"path":path.unwrap_or_else(||local.to_string_lossy().into_owned()),"name":local.file_name().unwrap_or_default().to_string_lossy()})
    }

    fn aliases(&self, local: &Path, resolved: &Path) -> Vec<String> {
        if let Some((entry, tail)) = self
            .mappings
            .iter()
            .filter_map(|entry| {
                let tail = local.strip_prefix(&entry.local_root).ok()?;
                Some((entry, tail))
            })
            .max_by_key(|(entry, _)| entry.local_root.components().count())
        {
            return vec![format!(
                "{}/{}",
                entry.remote_root.trim_end_matches('/'),
                portable(tail)
            )];
        }
        let mut paths = vec![portable(local)];
        if local != resolved {
            paths.push(portable(resolved));
        }
        paths
    }

    pub(super) fn set(&mut self, client: &StarlarkDebugClient, args: &Value) -> Result<Value> {
        let raw = args["source"]["path"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("setBreakpoints requires source.path")?;
        let path = if raw.starts_with("file:") {
            Url::parse(raw)?
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("invalid file URI"))?
        } else {
            ensure!(!raw.contains("://"), "only file sources are supported");
            self.cwd
                .as_ref()
                .map_or_else(|| PathBuf::from(raw), |cwd| cwd.join(raw))
        };
        let key = canonical(&path);
        let mut next = FileBreakpoints {
            aliases: self.aliases(&path, &key),
            local: path,
            points: Vec::new(),
        };

        // Bazel keeps only the last breakpoint per line. Report the displaced
        // entries to the client and never silently drop unsupported conditions.
        let mut seen = HashSet::new();
        let mut replies = Vec::new();
        let requested = args["breakpoints"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        for bp in requested.iter().rev() {
            let line = bp["line"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .and_then(|n| n.checked_add(self.line_offset))
                .filter(|n| *n > 0);
            let mut reply = json!({"verified":false, "source":args["source"]});
            let message = if let Some(line) = line {
                reply["line"] = json!(self.line(line));
                if !bp["logMessage"].is_null() || !bp["hitCondition"].is_null() {
                    "Bazel does not support logpoints or hit counts"
                } else if !bp["condition"].is_null() && !bp["condition"].is_string() {
                    "Expected a Starlark expression as the condition"
                } else if !seen.insert(line) {
                    "Bazel accepts only the last breakpoint on a line"
                } else {
                    self.next_id += 1;
                    reply["id"] = json!(self.next_id);
                    next.points.push(Point {
                        id: self.next_id,
                        line,
                        condition: bp["condition"].as_str().unwrap_or_default().to_owned(),
                        verified: false,
                    });
                    "Bazel accepted the breakpoint list. Waiting for the first hit"
                }
            } else {
                "Invalid breakpoint line"
            };
            reply["message"] = json!(message);
            replies.push(reply);
        }
        replies.reverse();
        let requests = self
            .files
            .iter()
            .filter(|(p, _)| *p != &key)
            .map(|(_, f)| f)
            .chain(std::iter::once(&next))
            .flat_map(FileBreakpoints::requests)
            .collect();
        client.set_breakpoints(requests)?;
        if next.points.is_empty() {
            self.files.remove(&key);
        } else {
            self.files.insert(key, next);
        }
        Ok(json!({"breakpoints": replies}))
    }

    pub(super) fn hit(&mut self, location: &Location) -> Option<(i64, Option<Value>)> {
        let path = location.path.replace('\\', "/");
        let file = self
            .files
            .values_mut()
            .find(|f| f.aliases.contains(&path))?;
        let point = file
            .points
            .iter_mut()
            .find(|bp| bp.line == location.line_number)?;
        let changed = !std::mem::replace(&mut point.verified, true);
        let id = point.id;
        let event = changed.then(||json!({
            "reason":"changed",
            "breakpoint":{"id":id,"verified":true,"line":self.line(location.line_number),"source":self.source(&location.path)}
        }));
        Some((id, event))
    }
}
