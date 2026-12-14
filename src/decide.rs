//! Rebuild decisions (ARCHITECTURE.md §9). Pure: the result depends only
//! on the definition, the record and the observations passed in.

use std::fmt;

use crate::fingerprint::{Fingerprint, GeneratedState};
use crate::fsops::FileKind;
use crate::identity::{ActionKey, Definition};
use crate::manifest::ActionId;
use crate::state::Record;

/// Why an action must run. All reasons are collected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    NoRecord,
    AlwaysRun,
    Forced,
    DefinitionChanged {
        diff: Vec<String>,
    },
    SourceChanged {
        path: String,
    },
    GeneratedInputChanged {
        path: String,
        producer: ActionId,
    },
    ToolChanged {
        argv0: String,
        old: Option<String>,
        new: String,
    },
    OutputMissing {
        path: String,
    },
    OutputNotRegularFile {
        path: String,
        kind: FileKind,
    },
    OutputModified {
        path: String,
    },
    OutputNotExclusive {
        path: String,
    },
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRecord => f.write_str("no record of a previous successful run"),
            Self::AlwaysRun => f.write_str("always runs (no outputs, not stamped)"),
            Self::Forced => f.write_str("forced"),
            Self::DefinitionChanged { diff } if diff.is_empty() => {
                f.write_str("definition changed")
            }
            Self::DefinitionChanged { diff } => {
                write!(f, "definition changed: {}", diff.join(", "))
            }
            Self::SourceChanged { path } => write!(f, "source changed: {path}"),
            Self::GeneratedInputChanged { path, producer } => {
                write!(f, "generated input changed: {path} (from {producer})")
            }
            Self::ToolChanged { argv0, old, new } => match old {
                Some(old) => write!(f, "tool changed: {argv0} ({old} -> {new})"),
                None => write!(f, "tool changed: {argv0} (now {new})"),
            },
            Self::OutputMissing { path } => write!(f, "output missing: {path}"),
            Self::OutputNotRegularFile { path, kind } => {
                write!(f, "output is a {kind}: {path}")
            }
            Self::OutputModified { path } => write!(f, "output modified: {path}"),
            Self::OutputNotExclusive { path } => {
                write!(f, "output has other hard links: {path}")
            }
        }
    }
}

/// Whether a generated input's producer is final in this build or may
/// still change it (`explain` only; during a build every producer is final
/// when its consumers are evaluated).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProducerState {
    Final,
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputSource {
    Source,
    Generated {
        producer: ActionId,
        state: ProducerState,
    },
}

/// One declared input as observed now. `None` means the file is absent
/// (only possible for a generated input whose producer is pending).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputFact {
    pub path: String,
    pub source: InputSource,
    pub observed: Option<Fingerprint>,
}

/// What a pending generated input looks like now, compared with this
/// action's record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingState {
    Matches,
    Differs,
    Missing,
}

impl fmt::Display for PendingState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Matches => "currently matches this action's record",
            Self::Differs => "currently differs from this action's record",
            Self::Missing => "currently missing",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInput {
    pub path: String,
    pub producer: ActionId,
    pub state: PendingState,
}

impl fmt::Display for PendingInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} from {} ({}), which may run first",
            self.path, self.producer, self.state
        )
    }
}

/// Everything known about an action at evaluation time.
#[derive(Debug, Clone)]
pub struct Facts<'a> {
    pub key: ActionKey,
    pub definition: &'a Definition,
    pub always_run: bool,
    pub forced: bool,
    pub inputs: &'a [InputFact],
    /// The external tool's (canonical path, fingerprint); `None` for a
    /// workspace tool, which is tracked as an input.
    pub tool: Option<(&'a str, Fingerprint)>,
    pub outputs: &'a [(String, GeneratedState)],
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decision {
    /// Definite reasons; empty means up to date unless something is pending.
    pub reasons: Vec<Reason>,
    /// Generated inputs whose producers may still run.
    pub pending: Vec<PendingInput>,
}

impl Decision {
    pub fn up_to_date(&self) -> bool {
        self.reasons.is_empty() && self.pending.is_empty()
    }
}

/// Collects every reason for `facts` against `record`.
///
/// Generated inputs are compared with **this action's record**, never with
/// whether their producer ran (early cutoff). Inputs whose producer is
/// pending are not reasons; they are reported separately.
pub fn decide(facts: &Facts<'_>, record: Option<&Record>) -> Decision {
    let mut decision = Decision::default();
    let reasons = &mut decision.reasons;
    if facts.forced {
        reasons.push(Reason::Forced);
    }
    if facts.always_run {
        reasons.push(Reason::AlwaysRun);
    } else if record.is_none() {
        reasons.push(Reason::NoRecord);
    }
    if let Some(record) = record
        && record.key != facts.key
    {
        reasons.push(Reason::DefinitionChanged {
            diff: facts.definition.diff(&record.definition),
        });
    }
    for input in facts.inputs {
        let recorded = record.and_then(|r| r.inputs.get(&input.path));
        let same = recorded.is_some() && recorded.copied() == input.observed;
        match &input.source {
            InputSource::Source => {
                if record.is_some() && !same {
                    reasons.push(Reason::SourceChanged {
                        path: input.path.clone(),
                    });
                }
            }
            InputSource::Generated {
                producer,
                state: ProducerState::Final,
            } => {
                if record.is_some() && !same {
                    reasons.push(Reason::GeneratedInputChanged {
                        path: input.path.clone(),
                        producer: producer.clone(),
                    });
                }
            }
            InputSource::Generated {
                producer,
                state: ProducerState::Pending,
            } => decision.pending.push(PendingInput {
                path: input.path.clone(),
                producer: producer.clone(),
                state: match input.observed {
                    None => PendingState::Missing,
                    Some(_) if same => PendingState::Matches,
                    Some(_) => PendingState::Differs,
                },
            }),
        }
    }
    if let (Some(record), Some((path, fingerprint))) = (record, facts.tool) {
        let recorded = record.tool.as_ref();
        if recorded.is_none_or(|(old_path, old)| old_path != path || *old != fingerprint) {
            reasons.push(Reason::ToolChanged {
                argv0: facts.definition.argv[0].clone(),
                old: recorded.map(|(p, f)| format!("{p} {}", f.short())),
                new: format!("{path} {}", fingerprint.short()),
            });
        }
    }
    for (path, state) in facts.outputs {
        let path = path.clone();
        match state {
            GeneratedState::Missing => reasons.push(Reason::OutputMissing { path }),
            GeneratedState::NotRegular(kind) => {
                reasons.push(Reason::OutputNotRegularFile { path, kind: *kind })
            }
            GeneratedState::Regular { nlink, .. } if *nlink != 1 => {
                reasons.push(Reason::OutputNotExclusive { path })
            }
            GeneratedState::Regular { observation, .. } => {
                if let Some(record) = record
                    && record.outputs.get(&path) != Some(&observation.fingerprint)
                {
                    reasons.push(Reason::OutputModified { path });
                }
            }
        }
    }
    decision
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::{FileObservation, StatSnapshot};
    use crate::fsops::FileId;
    use crate::identity::DeclaredInput;
    use std::collections::BTreeMap;

    fn fp(byte: u8) -> Fingerprint {
        Fingerprint {
            hash: [byte; 32],
            size: 1,
            executable: false,
        }
    }

    fn regular(byte: u8, nlink: u32) -> GeneratedState {
        GeneratedState::Regular {
            observation: FileObservation {
                fingerprint: fp(byte),
                stat: StatSnapshot {
                    id: FileId {
                        dev_major: 0,
                        dev_minor: 0,
                        ino: 1,
                    },
                    size: 1,
                    mtime: (0, 0),
                    ctime: (0, 0),
                },
            },
            nlink,
        }
    }

    fn definition() -> Definition {
        Definition {
            argv: vec!["cc".into()],
            env: BTreeMap::new(),
            cwd: ".".into(),
            inputs: vec![
                DeclaredInput {
                    role: "explicit".into(),
                    path: "a.c".into(),
                },
                DeclaredInput {
                    role: "implicit".into(),
                    path: "build/gen.h".into(),
                },
            ],
            outputs: vec!["build/a.o".into()],
            stamp: false,
        }
    }

    fn record() -> Record {
        let definition = definition();
        Record {
            key: definition.key(),
            inputs: [("a.c".to_owned(), fp(1)), ("build/gen.h".to_owned(), fp(2))]
                .into_iter()
                .collect(),
            tool: Some(("/usr/bin/cc".into(), fp(3))),
            outputs: [("build/a.o".to_owned(), fp(4))].into_iter().collect(),
            definition,
            finished_at: 0,
            duration_ms: 0,
        }
    }

    fn gen_input(byte: Option<u8>, state: ProducerState) -> InputFact {
        InputFact {
            path: "build/gen.h".into(),
            source: InputSource::Generated {
                producer: ActionId::new("gen"),
                state,
            },
            observed: byte.map(fp),
        }
    }

    fn source(byte: u8) -> InputFact {
        InputFact {
            path: "a.c".into(),
            source: InputSource::Source,
            observed: Some(fp(byte)),
        }
    }

    struct Case {
        definition: Definition,
        inputs: Vec<InputFact>,
        tool: Option<(&'static str, Fingerprint)>,
        outputs: Vec<(String, GeneratedState)>,
        always_run: bool,
        forced: bool,
    }

    impl Case {
        fn unchanged() -> Self {
            Self {
                definition: definition(),
                inputs: vec![source(1), gen_input(Some(2), ProducerState::Final)],
                tool: Some(("/usr/bin/cc", fp(3))),
                outputs: vec![("build/a.o".into(), regular(4, 1))],
                always_run: false,
                forced: false,
            }
        }

        fn decide(&self, record: Option<&Record>) -> Decision {
            decide(
                &Facts {
                    key: self.definition.key(),
                    definition: &self.definition,
                    always_run: self.always_run,
                    forced: self.forced,
                    inputs: &self.inputs,
                    tool: self.tool,
                    outputs: &self.outputs,
                },
                record,
            )
        }
    }

    #[test]
    fn unchanged_action_is_up_to_date() {
        assert!(Case::unchanged().decide(Some(&record())).up_to_date());
    }

    #[test]
    fn missing_record_forced_and_always_run() {
        assert_eq!(Case::unchanged().decide(None).reasons, [Reason::NoRecord]);
        let mut case = Case::unchanged();
        case.forced = true;
        assert_eq!(case.decide(Some(&record())).reasons, [Reason::Forced]);
        let mut case = Case::unchanged();
        case.always_run = true;
        assert_eq!(case.decide(None).reasons, [Reason::AlwaysRun]);
    }

    #[test]
    fn all_reasons_are_collected() {
        let mut case = Case::unchanged();
        case.definition.env.insert("PATH".into(), "/bin".into());
        case.inputs = vec![source(9), gen_input(Some(8), ProducerState::Final)];
        case.tool = Some(("/usr/bin/cc", fp(7)));
        case.outputs = vec![("build/a.o".into(), GeneratedState::Missing)];
        let reasons = case.decide(Some(&record())).reasons;
        assert_eq!(
            reasons,
            [
                Reason::DefinitionChanged {
                    diff: vec!["env PATH (added)".into()]
                },
                Reason::SourceChanged { path: "a.c".into() },
                Reason::GeneratedInputChanged {
                    path: "build/gen.h".into(),
                    producer: ActionId::new("gen")
                },
                Reason::ToolChanged {
                    argv0: "cc".into(),
                    old: Some(format!("/usr/bin/cc {}", fp(3).short())),
                    new: format!("/usr/bin/cc {}", fp(7).short()),
                },
                Reason::OutputMissing {
                    path: "build/a.o".into()
                },
            ]
        );
    }

    #[test]
    fn output_states_give_distinct_reasons() {
        for (state, expected) in [
            (
                GeneratedState::NotRegular(FileKind::Symlink),
                Reason::OutputNotRegularFile {
                    path: "build/a.o".into(),
                    kind: FileKind::Symlink,
                },
            ),
            (
                regular(4, 2),
                Reason::OutputNotExclusive {
                    path: "build/a.o".into(),
                },
            ),
            (
                regular(5, 1),
                Reason::OutputModified {
                    path: "build/a.o".into(),
                },
            ),
        ] {
            let mut case = Case::unchanged();
            case.outputs = vec![("build/a.o".into(), state)];
            assert_eq!(case.decide(Some(&record())).reasons, [expected]);
        }
    }

    #[test]
    fn executable_bit_is_part_of_the_comparison() {
        let mut case = Case::unchanged();
        let mut changed = fp(1);
        changed.executable = true;
        case.inputs[0].observed = Some(changed);
        assert_eq!(
            case.decide(Some(&record())).reasons,
            [Reason::SourceChanged { path: "a.c".into() }]
        );
    }

    // Early cutoff: only the content of a generated input matters, not
    // whether its producer ran.
    #[test]
    fn generated_input_with_identical_content_is_not_a_reason() {
        let case = Case::unchanged();
        assert!(case.decide(Some(&record())).up_to_date());
    }

    #[test]
    fn pending_generated_inputs_are_not_reasons() {
        for (observed, state) in [
            (Some(2), PendingState::Matches),
            (Some(5), PendingState::Differs),
            (None, PendingState::Missing),
        ] {
            let mut case = Case::unchanged();
            case.inputs[1] = gen_input(observed, ProducerState::Pending);
            let decision = case.decide(Some(&record()));
            assert!(decision.reasons.is_empty(), "{decision:?}");
            assert_eq!(decision.pending[0].state, state);
        }
    }

    #[test]
    fn workspace_tool_has_no_tool_reason() {
        let mut case = Case::unchanged();
        case.tool = None;
        assert!(case.decide(Some(&record())).up_to_date());
    }
}
