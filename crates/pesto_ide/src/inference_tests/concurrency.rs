//! Use channel handshakes to hold the writer across an actual file check.
//! Timeouts only detect blocked progress. No result depends on worker speed.
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pesto_common::Db as _;

use super::*;
use crate::AnalysisSnapshot;
use crate::Cancelled;
use crate::RequestClass;

const TIMEOUT: Duration = Duration::from_secs(5);

fn position() -> FilePosition {
    FilePosition {
        file_id: FileId(0),
        pos: u32::try_from(MAIN.rfind("value").unwrap() + 1)
            .unwrap()
            .into(),
    }
}

fn hold_check(
    snapshot: AnalysisSnapshot,
) -> (mpsc::Sender<()>, thread::JoinHandle<Result<(), Cancelled>>) {
    let (started, waiting) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let worker = thread::spawn(move || {
        snapshot.query(move |db| {
            let file = db.get_file(FileId(0)).unwrap();
            db.gcx.with_tcx(db, move |tcx| {
                let _ = tcx.diagnostics_for_file(file);
                started.send(()).unwrap();
                // Simulate more work after evaluation, before publication.
                let _ = blocked.recv_timeout(TIMEOUT * 2);
            });
        })
    });
    waiting.recv_timeout(TIMEOUT).unwrap();
    (release, worker)
}

#[test]
fn editor_can_infer_the_same_import_during_a_file_check() {
    let (analysis, _) = setup_lib(Some("value = 123\n"));
    let expected = inspect(&setup_lib(Some("value = 123\n")).0, MAIN);
    let (release, writer) = hold_check(analysis.snapshot());
    let read = analysis.interactive_snapshot();
    let (done, completion) = mpsc::channel();
    let reader = thread::spawn(move || {
        done.send(read.inferred_type(position())).unwrap();
    });
    let result = completion.recv_timeout(TIMEOUT);
    drop(release);
    writer.join().unwrap().unwrap();
    reader.join().unwrap();
    assert_eq!(
        result
            .expect("editor waited for the diagnostic writer")
            .unwrap(),
        expected.0
    );
    assert_eq!(inspect(&analysis, MAIN), expected);
}

#[test]
fn cancelled_waiter_does_not_queue_behind_active_inference() {
    let (analysis, _) = setup_lib(Some("value = 123\n"));
    let (release, writer) = hold_check(analysis.snapshot());
    let read = analysis.snapshot();
    let cancel = analysis.db.gcx.cancel();
    let (done, completion) = mpsc::channel();
    let reader = thread::spawn(move || {
        done.send(read.inferred_type(position())).unwrap();
    });
    let result = completion.recv_timeout(TIMEOUT);
    drop(release);
    assert!(matches!(
        writer.join().unwrap(),
        Err(Cancelled::Typecheck(_))
    ));
    reader.join().unwrap();
    drop(cancel);
    assert!(matches!(
        result.expect("cancelled request waited for a worker"),
        Err(Cancelled::Typecheck(_))
    ));
    assert_eq!(
        inspect(&analysis, MAIN),
        inspect(&setup_lib(Some("value = 123\n")).0, MAIN)
    );
}

#[test]
fn cancelling_one_waiter_leaves_the_active_editor_and_diagnostics_usable() {
    let (analysis, _) = setup_lib(Some("value = 123\n"));
    let (release, writer) = hold_check(analysis.interactive_snapshot());
    let cancelled = Arc::new(AtomicBool::new(false));
    let read = analysis.request_snapshot(RequestClass::Interactive, Arc::clone(&cancelled));
    let (began, started) = mpsc::channel();
    let (done, completion) = mpsc::channel();
    let reader = thread::spawn(move || {
        began.send(()).unwrap();
        done.send(read.inferred_type(position())).unwrap();
    });
    started.recv_timeout(TIMEOUT).unwrap();
    cancelled.store(true, Ordering::Relaxed);
    let result = completion.recv_timeout(TIMEOUT);
    drop(release);
    writer.join().unwrap().unwrap();
    reader.join().unwrap();
    assert!(matches!(
        result.expect("request held its worker until another query completed"),
        Err(Cancelled::Typecheck(_))
    ));
    let expected = inspect(&analysis, MAIN);
    assert_eq!(
        analysis
            .interactive_snapshot()
            .inferred_type(position())
            .unwrap(),
        expected.0
    );
    assert_eq!(
        analysis.snapshot().diagnostics(FileId(0)).unwrap(),
        expected.1
    );
}

#[test]
fn revision_cancellation_rolls_back_both_active_writers() {
    let (analysis, _) = setup_lib(Some("value = 123\n"));
    let (release_check, check) = hold_check(analysis.snapshot());
    let (release_read, read) = hold_check(analysis.interactive_snapshot());
    let cancel = analysis.db.gcx.cancel();
    drop(release_check);
    drop(release_read);
    for writer in [check, read] {
        assert!(matches!(
            writer.join().unwrap(),
            Err(Cancelled::Typecheck(_))
        ));
    }
    drop(cancel);
    for snapshot in [analysis.snapshot(), analysis.interactive_snapshot()] {
        assert!(snapshot.diagnostics(FileId(0)).unwrap().is_empty());
        assert!(snapshot.diagnostics(FileId(0)).unwrap().is_empty());
    }
    let stats = analysis.inference_stats();
    assert!(stats.contains("file_hits=2 file_misses=2 "), "{stats}");
}

#[test]
fn both_writers_observe_one_specialization_budget() {
    use std::fmt::Write as _;

    let mut text = String::from("def identity(arg):\n    return arg\n\n");
    for i in 1..=48 {
        writeln!(&mut text, "v{i} = identity(({}))", "1,".repeat(i)).unwrap();
    }
    let at = |i| FilePosition {
        file_id: FileId(0),
        pos: u32::try_from(text.find(&format!("v{i} =")).unwrap() + 1)
            .unwrap()
            .into(),
    };
    for editor_first in [false, true] {
        let (analysis, _) = create(&[(APIContext::Bzl, &text)]);
        let check = analysis.snapshot();
        let editor = analysis.interactive_snapshot();
        if editor_first {
            editor.inferred_type(at(48)).unwrap().unwrap();
        }
        assert!(check.diagnostics(FileId(0)).unwrap().is_empty());
        // Inspect in the opposite order from the file walk. A fresh budget
        // would specialize the calls that the first writer had to widen.
        for i in (1..=48).rev() {
            let expected = check.inferred_type(at(i)).unwrap().unwrap();
            assert_eq!(
                editor.inferred_type(at(i)).unwrap().unwrap(),
                expected,
                "shape {i}, editor_first={editor_first}"
            );
        }
    }
}

#[test]
fn concurrent_imports_and_diagnostics_match_fresh_results_after_edits() {
    let (mut warm, _) = setup_lib(Some("value = 0\n"));
    for body in [
        "value = 1\n",
        "value = missing\n",
        "load('//:main.bzl', 'out')\nvalue = out\n",
        "value = 'new'\n",
    ] {
        let mut change = Change::default();
        change.update_file(FileId(1), body.into());
        warm.apply_change(change);
        let cold = setup_lib(Some(body)).0;
        let expected = inspect(&cold, MAIN);
        let read = warm.interactive_snapshot();
        let check = warm.snapshot();
        let other = thread::spawn(move || check.diagnostics(FileId(0)).unwrap());
        for _ in 0..3 {
            assert_eq!(
                read.inferred_type(position()).unwrap(),
                expected.0,
                "{body}"
            );
        }
        assert_eq!(other.join().unwrap(), expected.1, "{body}");
        assert_eq!(inspect(&warm, MAIN), expected);
    }
}
