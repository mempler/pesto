//! A pause owns one stack snapshot, including its scope and value handles.
//! Replacing or removing it expires all of those handles together. The adapter
//! never recycles IDs, even when a restarted target reuses Bazel thread IDs.
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use pesto_bazel::debug_client::StarlarkDebugClient;
use pesto_bazel::starlark_debugging::Frame;
use pesto_bazel::starlark_debugging::Location;
use pesto_bazel::starlark_debugging::Stepping;
use pesto_bazel::starlark_debugging::Value as StarlarkValue;
use serde_json::Value;
use serde_json::json;

use super::DapSession;

#[derive(Default)]
pub(super) struct Inspection {
    pauses: BTreeMap<i64, Pause>,
    handles: Handles,
}

#[derive(Default)]
struct Handles(i32);

impl Handles {
    fn allocate(&mut self) -> Result<i32> {
        self.0 = self.0.checked_add(1).context("DAP handle limit reached")?;
        Ok(self.0)
    }
}

#[derive(Default)]
struct Pause {
    name: String,
    frames: Option<Vec<StackFrame>>,
    variables: HashMap<i32, Variables>,
    // Bazel IDs are meaningful only within this thread's current pause.
    objects: HashMap<i64, i32>,
}

struct StackFrame {
    id: i32,
    name: String,
    location: Option<Location>,
    scopes: Vec<Scope>,
}

struct Scope {
    name: String,
    reference: i32,
}

enum Variables {
    Pending(i64),
    Ready(Arc<[StarlarkValue]>),
}

impl Inspection {
    pub(super) fn paused(&mut self, thread_id: i64, name: String) {
        self.pauses.insert(
            thread_id,
            Pause {
                name,
                ..Pause::default()
            },
        );
    }

    pub(super) fn continued(&mut self, thread_id: i64) {
        if thread_id == 0 {
            self.clear();
        } else {
            self.pauses.remove(&thread_id);
        }
    }

    pub(super) fn clear(&mut self) {
        self.pauses.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pauses.is_empty()
    }

    fn frame(&self, id: i32) -> Result<(i64, usize, &StackFrame)> {
        for (&thread_id, pause) in &self.pauses {
            if let Some(frames) = &pause.frames
                && let Some((index, frame)) = frames.iter().enumerate().find(|(_, f)| f.id == id)
            {
                return Ok((thread_id, index, frame));
            }
        }
        bail!("unknown or expired frameId: {id}")
    }
}

impl Pause {
    fn cache_stack(&mut self, raw: Vec<Frame>, handles: &mut Handles) -> Result<()> {
        let mut frames = Vec::with_capacity(raw.len());
        for frame in raw {
            let mut scopes = Vec::with_capacity(frame.scope.len());
            for scope in frame.scope {
                let reference = handles.allocate()?;
                self.variables
                    .insert(reference, Variables::Ready(scope.binding.into()));
                scopes.push(Scope {
                    name: scope.name,
                    reference,
                });
            }
            frames.push(StackFrame {
                id: handles.allocate()?,
                name: if frame.function_name.is_empty() {
                    "<toplevel>".into()
                } else {
                    frame.function_name
                },
                location: frame.location,
                scopes,
            });
        }
        self.frames = Some(frames);
        Ok(())
    }

    // Bazel 9 can expose locals through ListFrames while Evaluate reports
    // them as undefined. Only use an exact, unambiguous binding from the
    // current top frame. Never try to evaluate a compound expression here.
    fn local_after_error(&self, expression: &str, error: &anyhow::Error) -> Option<StarlarkValue> {
        let (first, rest) = expression.as_bytes().split_first()?;
        if !(*first == b'_' || first.is_ascii_alphabetic())
            || !rest.iter().all(|c| *c == b'_' || c.is_ascii_alphanumeric())
            || error.to_string() != format!("name '{expression}' is not defined")
        {
            return None;
        }
        let mut found = None;
        for scope in &self.frames.as_ref()?.first()?.scopes {
            let Variables::Ready(bindings) = self.variables.get(&scope.reference)? else {
                return None;
            };
            for binding in bindings.iter().filter(|v| v.label == expression) {
                if scope.name != "local" || found.is_some() {
                    return None;
                }
                found = Some(binding);
            }
        }
        found.cloned()
    }

    fn child_handle(&mut self, value: &StarlarkValue, handles: &mut Handles) -> Result<i32> {
        if !value.has_children || value.id == 0 {
            return Ok(0);
        }
        if let Some(&id) = self.objects.get(&value.id) {
            return Ok(id);
        }
        let id = handles.allocate()?;
        self.objects.insert(value.id, id);
        self.variables.insert(id, Variables::Pending(value.id));
        Ok(id)
    }
}

fn thread_id(args: &Value) -> Result<i64> {
    args["threadId"]
        .as_i64()
        .filter(|&id| id >= 0)
        .context("missing or invalid threadId")
}

fn handle(args: &Value, key: &str) -> Result<i32> {
    args[key]
        .as_i64()
        .and_then(|id| i32::try_from(id).ok())
        .with_context(|| format!("missing or invalid {key}"))
}

fn page(args: &Value, start: &str, count: &str) -> Result<(usize, usize)> {
    let parse = |key: &str| match args.get(key) {
        None => Ok(0),
        Some(value) => value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(|n| n as usize)
            .with_context(|| format!("{key} must be a nonnegative integer")),
    };
    let count = parse(count)?;
    Ok((parse(start)?, if count == 0 { usize::MAX } else { count }))
}

fn indexed(value: &StarlarkValue) -> bool {
    value
        .label
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
}

impl DapSession {
    fn inspection_client(&self) -> Result<&StarlarkDebugClient> {
        self.debug_client
            .as_deref()
            .context("not connected to Bazel debug server")
    }

    pub(super) fn handle_threads(&self) -> Value {
        let threads: Vec<_> = self
            .inspection
            .pauses
            .iter()
            .map(|(id, pause)| json!({"id":id, "name":pause.name}))
            .collect();
        json!({"threads":threads})
    }

    pub(super) fn handle_stack_trace(&mut self, args: &Value) -> Result<Value> {
        let thread_id = thread_id(args)?;
        let (start, count) = page(args, "startFrame", "levels")?;
        let pause = self
            .inspection
            .pauses
            .get_mut(&thread_id)
            .context("thread is not paused")?;
        if pause.frames.is_none() {
            let client = self
                .debug_client
                .as_deref()
                .context("not connected to Bazel debug server")?;
            pause.cache_stack(client.list_frames(thread_id)?, &mut self.inspection.handles)?;
        }
        let frames = pause.frames.as_deref().unwrap_or_default();
        let stack: Vec<_> = frames
            .iter()
            .skip(start)
            .take(count)
            .map(|frame| {
                let mut obj = json!({"id":frame.id,"name":frame.name,"line":0,"column":0});
                if let Some(location) = &frame.location {
                    obj["line"] = json!(self.sources.line(location.line_number));
                    obj["column"] = json!(self.sources.column(location.column_number));
                    if !location.path.is_empty() {
                        obj["source"] = self.sources.source(&location.path);
                    }
                }
                obj
            })
            .collect();
        Ok(json!({"stackFrames":stack,"totalFrames":frames.len()}))
    }

    pub(super) fn handle_scopes(&self, args: &Value) -> Result<Value> {
        let (_, _, frame) = self.inspection.frame(handle(args, "frameId")?)?;
        let scopes: Vec<_> = frame
            .scopes
            .iter()
            .map(|scope| {
                json!({
                    "name":scope.name,
                    "variablesReference":scope.reference,
                    "expensive":false
                })
            })
            .collect();
        Ok(json!({"scopes":scopes}))
    }

    pub(super) fn handle_variables(&mut self, args: &Value) -> Result<Value> {
        let reference = handle(args, "variablesReference")?;
        let (start, count) = page(args, "start", "count")?;
        let filter = match args.get("filter").map(Value::as_str) {
            None => None,
            Some(Some("indexed")) => Some(true),
            Some(Some("named")) => Some(false),
            _ => bail!("expected named or indexed variable filter"),
        };

        // Bazel returns every child in one response. Keep that snapshot across
        // DAP pages and assign handles only to children the editor requested.
        let Inspection { pauses, handles } = &mut self.inspection;
        let (&thread_id, pause) = pauses
            .iter_mut()
            .find(|(_, p)| p.variables.contains_key(&reference))
            .with_context(|| format!("unknown or expired variablesReference: {reference}"))?;
        let values = match &pause.variables[&reference] {
            Variables::Ready(values) => Arc::clone(values),
            Variables::Pending(id) => {
                let client = self
                    .debug_client
                    .as_deref()
                    .context("not connected to Bazel debug server")?;
                let values = Arc::from(client.get_children(thread_id, *id)?);
                pause
                    .variables
                    .insert(reference, Variables::Ready(Arc::clone(&values)));
                values
            }
        };

        let mut variables = Vec::new();
        for value in values
            .iter()
            .filter(|v| filter.is_none_or(|want| indexed(v) == want))
            .skip(start)
            .take(count)
        {
            let mut obj = json!({
                "name":value.label,
                "value":value.description,
                "variablesReference":pause.child_handle(value, handles)?
            });
            if !value.r#type.is_empty() {
                obj["type"] = json!(value.r#type);
            }
            variables.push(obj);
        }
        Ok(json!({"variables":variables}))
    }

    pub(super) fn handle_evaluate(&mut self, args: &Value) -> Result<Value> {
        // EvaluateRequest accepts a thread ID but no frame selector. A DAP
        // request without a frame means global scope, which Bazel cannot select.
        let id = handle(args, "frameId").context("Bazel evaluation requires a paused top frame")?;
        let (thread_id, index, _) = self.inspection.frame(id)?;
        ensure!(
            index == 0,
            "Bazel can evaluate only in the current top frame"
        );
        let expression = args["expression"].as_str().context("missing expression")?;
        let result = self
            .inspection_client()?
            .evaluate(thread_id, expression.to_owned());
        let pause = self
            .inspection
            .pauses
            .get_mut(&thread_id)
            .context("thread is not paused")?;
        let result =
            result.or_else(|error| pause.local_after_error(expression, &error).ok_or(error))?;
        let reference = pause.child_handle(&result, &mut self.inspection.handles)?;
        let mut obj = json!({"result":result.description,"variablesReference":reference});
        if !result.r#type.is_empty() {
            obj["type"] = json!(result.r#type);
        }
        Ok(obj)
    }

    fn resume(&mut self, thread_id: i64, stepping: Stepping) -> Result<()> {
        self.inspection_client()?
            .continue_execution(thread_id, stepping)?;
        self.inspection.continued(thread_id);
        Ok(())
    }

    pub(super) fn handle_continue(&mut self, args: &Value, stepping: Stepping) -> Result<Value> {
        let id = thread_id(args)?;
        let single = match args.get("singleThread") {
            Some(value) => value.as_bool().context("singleThread must be a boolean")?,
            None => false,
        };
        ensure!(
            self.inspection.pauses.contains_key(&id),
            "thread {id} is not paused"
        );
        if stepping == Stepping::None {
            self.resume(if single { id } else { 0 }, stepping)?;
            return Ok(json!({"allThreadsContinued":!single}));
        }

        // Bazel ignores the stepping mode for thread 0. Step the selected
        // thread first, then release its paused peers individually.
        self.resume(id, stepping)?;
        if !single {
            while let Some((&peer, _)) = self.inspection.pauses.first_key_value() {
                self.resume(peer, Stepping::None)?;
            }
        }
        Ok(json!({}))
    }

    pub(super) fn handle_pause(&self, args: &Value) -> Result<Value> {
        self.inspection_client()?.pause_thread(thread_id(args)?)?;
        Ok(json!({}))
    }
}
