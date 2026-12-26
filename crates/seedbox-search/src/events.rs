//! What happened in a run, read from its trace once for everything that asks:
//! what counts as new behaviour, where to aim a fault, and which message
//! carried one machine's doings to another.
use crate::signals::normalize_line;
use seedbox_branch::{Entry, Trace};
use seedbox_driver::driver::{EventKind, MachineId, Transition};
use seedbox_machine::machine::Timestamp;

/// One thing that happened.
pub(crate) struct Happening<'a> {
    pub at: Timestamp,
    /// The machine the trace files it under: none for a breakpoint, which the
    /// Driver reports.
    pub machine: Option<MachineId>,
    pub what: What<'a>,
}

pub(crate) enum What<'a> {
    Said(&'a str),
    Ready,
    Exited(u8),
    /// The Driver paused, crashed, rebooted, ... the machine.
    Changed(&'a Transition),
    Reached {
        name: &'a str,
        machine: MachineId,
    },
}

/// What happened from record `from` on, oldest first.
pub(crate) fn happenings(trace: &Trace, from: usize) -> impl Iterator<Item = Happening<'_>> {
    trace.since(from).filter_map(|record| {
        let what = match &record.entry {
            Entry::Line { text, .. } => What::Said(text),
            Entry::Ready => What::Ready,
            Entry::Exit { code } => What::Exited(*code),
            Entry::Transition { change, .. } => What::Changed(change),
            Entry::Event(kind) => match kind.as_ref() {
                EventKind::BreakHit { name, machine, .. } => What::Reached {
                    name,
                    machine: *machine,
                },
                _ => return None,
            },
        };
        Some(Happening {
            at: record.at,
            machine: record.machine,
            what,
        })
    })
}

impl Happening<'_> {
    /// The machine it happened on.
    pub fn on(&self) -> Option<MachineId> {
        match self.what {
            What::Reached { machine, .. } => Some(machine),
            _ => self.machine,
        }
    }
}

impl What<'_> {
    /// What it is whenever and wherever it happens: a tag for its kind, and its
    /// text without the parts that differ each time. None for an empty line.
    pub fn identity(&self) -> Option<(u8, String)> {
        Some(match self {
            Self::Said(text) => (1, Some(normalize_line(text)).filter(|t| !t.is_empty())?),
            Self::Ready => (2, "ready".to_owned()),
            Self::Exited(code) => (2, format!("exit:{code}")),
            Self::Changed(change) => (3, format!("{change:?}")),
            Self::Reached { name, .. } => (5, (*name).to_owned()),
        })
    }
}
