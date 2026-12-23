use std::mem;

use crate::NESTING_ERROR;
use crate::Output;
use crate::SyntaxKind;

/// A step in the process of building a syntax tree.
#[derive(Debug)]
pub enum Step {
    Start { kind: SyntaxKind },
    Finish,
    Token { kind: SyntaxKind },
    Error { message: String },
}

/// Raw events produced by the processor. They contain additional fields, such
/// as `forward_parent`, and thus are unsuitable for direct usage; instead, we need
/// to run postprocessing steps to clean up the events.
#[derive(Debug)]
pub(crate) enum StepEvent {
    Start {
        kind: SyntaxKind,
        forward_parent: Option<u32>,
    },
    Finish,
    Token {
        kind: SyntaxKind,
    },
    Error {
        message: String,
    },
    Tombstone,
}

pub(super) fn postprocess_step_events(mut events: Vec<StepEvent>, max_depth: usize) -> Output {
    let mut steps = Vec::new();
    let mut forward_parent_kinds = Vec::new();
    let mut depth = 0;
    let mut boundary = None;
    let mut reported_limit = false;

    for i in 0..events.len() {
        match mem::replace(&mut events[i], StepEvent::Tombstone) {
            StepEvent::Start {
                kind,
                forward_parent,
            } => {
                let mut fp = forward_parent;
                forward_parent_kinds.push(kind);
                while let Some(forward_parent_pos) = fp {
                    match mem::replace(
                        &mut events[forward_parent_pos as usize],
                        StepEvent::Tombstone,
                    ) {
                        StepEvent::Start {
                            kind,
                            forward_parent,
                        } => {
                            fp = forward_parent;
                            forward_parent_kinds.push(kind);
                        }
                        StepEvent::Tombstone => (),
                        _ => unreachable!(),
                    }
                }
                for kind in forward_parent_kinds.iter().rev().copied() {
                    // The true depth is known only after resolving precede().
                    // Allow leaves at the limit. On their first child, replace
                    // that subtree with one flat ERROR and keep all its tokens.
                    depth += 1;
                    if depth == max_depth {
                        boundary = Some(steps.len());
                    }
                    if depth <= max_depth {
                        steps.push(Step::Start { kind });
                    } else if let Some(start) = boundary.take() {
                        steps[start] = Step::Start {
                            kind: SyntaxKind::ERROR,
                        };
                        // One chain can cross the boundary through both the
                        // receiver and the arguments of successive calls.
                        if !reported_limit {
                            steps.push(Step::Error {
                                message: NESTING_ERROR.into(),
                            });
                            reported_limit = true;
                        }
                    }
                }
                forward_parent_kinds.clear();
            }
            StepEvent::Finish => {
                if depth <= max_depth {
                    steps.push(Step::Finish);
                }
                depth -= 1;
            }
            StepEvent::Token { kind } => {
                if matches!(kind, SyntaxKind::NEWLINE | SyntaxKind::SEMI) {
                    reported_limit = false;
                }
                steps.push(Step::Token { kind });
            }
            StepEvent::Error { message } if depth <= max_depth => {
                steps.push(Step::Error { message });
            }
            StepEvent::Error { .. } | StepEvent::Tombstone => (),
        }
    }

    Output { steps }
}
