//! Drive completions one at a time to test admission independently of OS scheduling.
use super::*;
use crate::event_loop::Event;
use crate::event_loop::Task;

fn hover(ws: &TempWorkspace, id: i32) -> Request {
    let uri = url_from_path_buf(ws.root.join("BUILD.bazel")).unwrap();
    Request::new(
        id.into(),
        "textDocument/hover".into(),
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}),
    )
}

fn symbols(id: i32) -> Request {
    Request::new(id.into(), "workspace/symbol".into(), json!({"query":"x"}))
}

fn next_completion(server: &Server) -> Task {
    server
        .task_pool_handle
        .receiver
        .recv_timeout(TIMEOUT)
        .unwrap()
}

#[test]
fn check_the_edited_file_first_without_dropping_open_importers() {
    let ws = TempWorkspace::new("edited_priority");
    let (_client, mut server) = make_server(&ws, false);
    {
        let mut documents = server.document_manager.write();
        documents.open(ws.root.join("lib.bzl"), 1, "value = 1\n".into());
        documents.open(
            ws.root.join("a.bzl"),
            1,
            "load(':lib.bzl', 'value')\n".into(),
        );
        documents.open(
            ws.root.join("b.bzl"),
            1,
            "load(':lib.bzl', 'value')\n".into(),
        );
    }
    let open = server.process_changes().unwrap();
    assert_eq!(open.len(), 3);
    // Whichever order the document map uses, each buffer can become active.
    for &edited in &open {
        server
            .document_manager
            .write()
            .modify(edited, "value = 2\n".into(), 2);
        let pending = server.process_changes().unwrap();
        let now = Instant::now();
        server.analysis_debouncer.schedule(pending, true, now);
        let mut order = Vec::new();
        while let Some(file) = server.analysis_debouncer.next(now) {
            order.push(file);
            server.analysis_debouncer.completed();
        }
        assert_eq!(order[0], edited);
        assert_eq!(order.len(), open.len());
        assert!(open.iter().all(|id| order.contains(id)));
    }
}

#[test]
fn document_scans_and_target_pages_leave_room_for_hover_and_diagnostics() {
    let ws = TempWorkspace::new("document_scan_reserve");
    let (_client, mut server) = make_server(&ws, false);
    Arc::get_mut(&mut server.config)
        .unwrap()
        .client
        .workspace_index = true;
    let (workers, release) = server.task_pool_handle.park_workers();
    let baseline = Arc::strong_count(&server.config);
    let uri = url_from_path_buf(ws.root.join("BUILD.bazel")).unwrap();
    let mut id = 1;
    for method in [
        "textDocument/documentSymbol",
        "textDocument/documentLink",
        "textDocument/foldingRange",
        "pesto/targets",
    ] {
        let params = if method == "pesto/targets" {
            json!({"limit": 10})
        } else {
            json!({"textDocument": {"uri": uri}})
        };
        for _ in 0..workers {
            server.handle_request(Request::new(id.into(), method.into(), &params), false);
            id += 1;
        }
    }
    assert_eq!(server.pending.len(), usize::try_from(id - 1).unwrap());
    // Only admitted work holds a snapshot with an Arc to the configuration.
    assert_eq!(Arc::strong_count(&server.config) - baseline, workers - 2);
    server.handle_request(hover(&ws, id), false);
    assert_eq!(Arc::strong_count(&server.config) - baseline, workers - 1);
    drop(release);
}

#[test]
fn interactive_requests_can_pass_scans_without_starving_them() {
    let ws = TempWorkspace::new("mixed_queue");
    let (_client, mut server) = make_server(&ws, false);
    let (workers, release) = server.task_pool_handle.park_workers();
    // Fill every request slot, then enqueue both classes in known order.
    for id in 1..workers {
        server.handle_request(hover(&ws, -i32::try_from(id).unwrap()), false);
    }
    server.handle_request(symbols(10), false);
    server.handle_request(symbols(11), false);
    for id in 1..=7 {
        server.handle_request(hover(&ws, id), false);
    }
    drop(release);
    // Hold all but one completion outside the event loop so exactly one job
    // can start on each turn, even when the machine has many cores.
    let mut initial: Vec<_> = (1..workers).map(|_| next_completion(&server)).collect();
    let mut completed = initial.pop().unwrap();
    for expected in [1, 2, 3, 10, 4, 5, 6, 11, 7] {
        server.handle_event(Event::Task(completed));
        completed = next_completion(&server);
        let Task::ResponseReady(_, Some(response)) = &completed else {
            panic!("expected response, got {completed:?}")
        };
        assert_eq!(response.id, expected.into());
    }
}

#[test]
fn index_summary_uses_one_scan_slot_and_drains_without_more_messages() {
    let ws = TempWorkspace::new("index_admission");
    let (client, mut server) = make_server(&ws, false);
    Arc::get_mut(&mut server.config)
        .unwrap()
        .client
        .workspace_index = true;
    let (workers, release) = server.task_pool_handle.park_workers();
    server.handle_event(Event::DiagnosticsDue);
    let baseline = Arc::strong_count(&server.config);
    for id in 1..=12 {
        server.handle_request(symbols(id), false);
    }
    assert_eq!(Arc::strong_count(&server.config) - baseline, workers - 3);
    server.workspace.changed();
    drop(release);
    // The superseded summary must return its slot. Only the new one publishes.
    let mut summaries = 0;
    for _ in 0..14 {
        let task = next_completion(&server);
        summaries += usize::from(matches!(task, Task::IndexStatus(..)));
        server.handle_event(Event::Task(task));
    }
    assert_eq!(summaries, 2);
    assert!(server.pending.is_empty());
    let updates = client
        .conn
        .receiver
        .try_iter()
        .filter(
            |msg| matches!(msg, Message::Notification(n) if n.method == "pesto/workspaceChanged"),
        )
        .count();
    assert_eq!(updates, 1);
}

#[test]
fn pending_index_summary_preserves_all_eight_interactive_queue_slots() {
    let ws = TempWorkspace::new("index_reserve");
    let (_client, mut server) = make_server(&ws, false);
    Arc::get_mut(&mut server.config)
        .unwrap()
        .client
        .workspace_index = true;
    server.requests = crate::dispatcher::RequestQueue::new(3);
    // Both request slots are occupied until the event loop sees a completion.
    server.handle_request(hover(&ws, -1), false);
    server.handle_request(hover(&ws, -2), false);
    for id in 1..=56 {
        server.handle_request(symbols(id), false);
    }
    server.handle_event(Event::DiagnosticsDue);
    for id in 57..=65 {
        server.handle_request(hover(&ws, id), false);
    }
    assert_eq!(server.pending.len(), 2 + 64);
    assert!(server.pending.contains_key(&64.into()));
    assert!(!server.pending.contains_key(&65.into()));
}

#[test]
fn waiting_summary_takes_a_fair_turn_with_only_one_scan_worker() {
    let ws = TempWorkspace::new("one_scan_worker");
    let (_client, mut server) = make_server(&ws, false);
    Arc::get_mut(&mut server.config)
        .unwrap()
        .client
        .workspace_index = true;
    server.requests = crate::dispatcher::RequestQueue::new(3);
    // One scan running, another already waiting. New scans must not pass a
    // queued index summary, which should capture the revision at admission.
    server.handle_request(symbols(1), false);
    server.handle_request(symbols(2), false);
    server.handle_event(Event::DiagnosticsDue);
    server.workspace.changed();
    server.handle_request(symbols(3), false);
    for expected in [1, 2] {
        let task = next_completion(&server);
        assert!(matches!(&task, Task::ResponseReady(_, Some(r)) if r.id == expected.into()));
        server.handle_event(Event::Task(task));
    }
    let summary = next_completion(&server);
    assert!(
        matches!(summary, Task::IndexStatus(revision, Some(_)) if revision == server.workspace.revision)
    );
    server.handle_event(Event::Task(summary));
    let last = next_completion(&server);
    assert!(matches!(&last, Task::ResponseReady(_, Some(r)) if r.id == 3.into()));
    server.handle_event(Event::Task(last));
    assert!(server.pending.is_empty());
}

// Drive the single diagnostic slot to completion. A silent document must not
// depend on how long the test machine takes to drain a worker queue.
struct Publications {
    ws: TempWorkspace,
    client: TestClient,
    server: Server,
}

impl Publications {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let ws = TempWorkspace::new(name);
        let (client, mut server) = make_server(&ws, false);
        server.analysis_debouncer = crate::debouncer::AnalysisDebouncer::new(Duration::ZERO);
        for &(name, source) in files {
            let path = ws.write(name, source);
            server.document_manager.write().open(path, 1, source.into());
        }
        let mut this = Self { ws, client, server };
        this.server.handle_event(Event::DiagnosticsDue);
        assert_eq!(this.drain().len(), files.len());
        this
    }

    fn edit(&mut self, name: &str, text: &str, version: i32) {
        let path = self.ws.root.join(name);
        let id = self
            .server
            .document_manager
            .read()
            .lookup_by_path_buf(&path)
            .unwrap();
        self.server
            .document_manager
            .write()
            .modify(id, text.into(), version);
        self.server.handle_event(Event::DiagnosticsDue);
    }

    fn drain(&mut self) -> Vec<(String, i32, bool)> {
        let deadline = Instant::now() + TIMEOUT;
        while !self.server.analysis_debouncer.idle() {
            let task = self
                .server
                .task_pool_handle
                .receiver
                .recv_deadline(deadline)
                .unwrap();
            self.server.handle_event(Event::Task(task));
        }
        let mut publications = Vec::new();
        for msg in self.client.conn.receiver.try_iter() {
            if let Message::Notification(n) = msg
                && n.method == "textDocument/publishDiagnostics"
            {
                let p: lsp_types::PublishDiagnosticsParams =
                    serde_json::from_value(n.params).unwrap();
                let path = crate::convert::path_buf_from_url(&p.uri).unwrap();
                publications.push((
                    path.strip_prefix(&self.ws.root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    p.version.unwrap(),
                    !p.diagnostics.is_empty(),
                ));
            }
        }
        publications.sort();
        publications
    }
}

#[test]
fn selective_diagnostics_publish_only_affected_callers_and_clear_stale_errors() {
    let source = "def a():\n    return 1\ndef b():\n    return True\n";
    let mut p = Publications::new(
        "diagnostic_callers",
        &[
            ("defs.bzl", source),
            ("a.bzl", "load('//:defs.bzl', 'a')\nout = a() + 1\n"),
            ("b.bzl", "load('//:defs.bzl', 'b')\nout = b()\n"),
            ("independent.bzl", "other = missing\n"),
        ],
    );
    p.edit("defs.bzl", &source.replace("return 1", "return 'oops'"), 2);
    assert_eq!(
        p.drain(),
        [("a.bzl".into(), 1, true), ("defs.bzl".into(), 2, false)]
    );
    p.edit("defs.bzl", source, 3);
    assert_eq!(
        p.drain(),
        [("a.bzl".into(), 1, false), ("defs.bzl".into(), 3, false)]
    );
    p.edit("defs.bzl", source, 4);
    assert_eq!(p.drain(), [("defs.bzl".into(), 4, false)]);
}

#[test]
fn selective_diagnostics_keep_unpublished_work_across_superseding_edits() {
    let mut p = Publications::new(
        "diagnostic_supersession",
        &[
            ("defs.bzl", "a = 1\n"),
            ("user.bzl", "load('//:defs.bzl', 'a')\nx = a + 1\n"),
            ("busy.bzl", "x = 0\n"),
            ("other.bzl", "x = 0\n"),
        ],
    );
    p.edit("defs.bzl", "a = 'bad'\n", 2);
    // Finish validation without delivering the first generation's task.
    let task = next_completion(&p.server);
    p.edit("busy.bzl", "x = 1\n", 2);
    p.edit("busy.bzl", "x = missing\n", 3);
    p.server.handle_event(Event::Task(task));
    assert_eq!(
        p.drain(),
        [
            ("busy.bzl".into(), 3, true),
            ("defs.bzl".into(), 2, false),
            ("user.bzl".into(), 1, true)
        ]
    );
}

#[test]
fn selective_diagnostics_track_visibility_even_for_previously_absent_targets() {
    let mut p = Publications::new(
        "diagnostic_visibility",
        &[
            ("pkg/BUILD.bazel", ""),
            (
                "user/BUILD.bazel",
                "filegroup(name='use', srcs=['//pkg:data'])\n",
            ),
            (
                "other/BUILD.bazel",
                "filegroup(name='other', tags=['//pkg:data'])\n",
            ),
        ],
    );
    p.edit(
        "pkg/BUILD.bazel",
        "filegroup(name='data', visibility=['//visibility:private'])\n",
        2,
    );
    assert_eq!(
        p.drain(),
        [
            ("pkg/BUILD.bazel".into(), 2, false),
            ("user/BUILD.bazel".into(), 1, true)
        ]
    );
    p.edit("pkg/BUILD.bazel", "", 3);
    assert_eq!(
        p.drain(),
        [
            ("pkg/BUILD.bazel".into(), 3, false),
            ("user/BUILD.bazel".into(), 1, false)
        ]
    );
}

#[test]
fn selective_diagnostics_track_module_exports_without_ordinary_loads() {
    let mut p = Publications::new(
        "diagnostic_extensions",
        &[
            ("ext.bzl", "feature = 1\n"),
            (
                "MODULE.bazel",
                "ext = use_extension('//:ext.bzl', 'feature')\n",
            ),
            ("other.bzl", "x = 0\n"),
        ],
    );
    p.edit("ext.bzl", "other = 1\n", 2);
    assert_eq!(
        p.drain(),
        [
            ("MODULE.bazel".into(), 1, true),
            ("ext.bzl".into(), 2, false)
        ]
    );
    p.edit("ext.bzl", "feature = 2\n", 3);
    assert_eq!(
        p.drain(),
        [
            ("MODULE.bazel".into(), 1, false),
            ("ext.bzl".into(), 3, false)
        ]
    );
}

#[test]
fn selective_diagnostics_handle_disk_edits_reopens_and_explicit_refreshes() {
    let source = "answer = 42\n";
    let mut p = Publications::new(
        "diagnostic_reopen",
        &[
            ("defs.bzl", source),
            (
                "user.bzl",
                "load('//:defs.bzl', 'answer')\nx = answer + 1\n",
            ),
            ("other.bzl", "x = missing\n"),
        ],
    );
    let defs = p.ws.root.join("defs.bzl");
    let other = p.ws.root.join("other.bzl");
    p.server.document_manager.write().close(&defs);
    p.server.handle_event(Event::DiagnosticsDue);
    assert!(p.drain().is_empty());

    // No editor owns the modified input, so select before taking a job.
    p.server
        .document_manager
        .write()
        .load_disk_file(defs, "answer = 'bad'\n".into());
    p.server.handle_event(Event::DiagnosticsDue);
    assert_eq!(p.drain(), [("user.bzl".into(), 1, true)]);

    // Reusing the version number and the text still creates a new session.
    let id = {
        let mut documents = p.server.document_manager.write();
        documents.close(&other);
        documents.open(other.clone(), 1, "x = missing\n".into());
        documents.lookup_by_path_buf(&other).unwrap()
    };
    p.server.handle_event(Event::DiagnosticsDue);
    assert_eq!(p.drain(), [("other.bzl".into(), 1, true)]);

    p.server.force_analysis_for_files.insert(id);
    p.server.handle_event(Event::DiagnosticsDue);
    assert_eq!(p.drain(), [("other.bzl".into(), 1, true)]);
}
