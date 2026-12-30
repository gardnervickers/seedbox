//! Which message carried one service's doings to another.
//!
//! What a service says is what it logs and, when it speaks HTTP/1, each request
//! and response it sends: a service that logs nothing still answers.
//!
//! A link is "a service said A, its next message reached another service, and
//! the next thing that one said was B", or "... and that message was lost".
//! Only what the messages show is claimed: that A came before B, not that it
//! caused it.
//!
//! Two links are the same when the same kinds of service said the same things,
//! whichever members they were. Which members is counted beside it.
use crate::{
    events::{happenings, What},
    signals::normalize_line,
};
use seedbox_branch::Trace;
use seedbox_driver::driver::{FrameFact, FrameFate, MachineId, Transition};
use seedbox_machine::machine::Timestamp;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    sync::Arc,
};

/// How long after a service did something its next message still tells of it,
/// and how long after that message what its receiver does can follow from it.
const SOON_NS: u64 = 100_000_000;

/// In the order they are taken when they are at the same time: what a service
/// did can be in the message it sends then, and a message can lead to what its
/// receiver does then.
enum Step {
    Arrived {
        to: MachineId,
        told: Told,
    },
    Did {
        machine: MachineId,
        what: Arc<str>,
    },
    /// Crashed or rebooted: nothing before it leads to anything after.
    Reset(MachineId),
    Sent {
        from: MachineId,
        to: MachineId,
        /// What it says, if that can be read.
        words: Option<Arc<str>>,
        /// When it arrives, unless it is lost.
        due: Option<u64>,
    },
}

impl Step {
    fn order(&self) -> u8 {
        match self {
            Self::Arrived { .. } => 0,
            Self::Did { .. } => 1,
            Self::Reset(_) => 2,
            Self::Sent { .. } => 3,
        }
    }
}

/// Steps by time, then [`Step::order`], then the order they were added in.
#[derive(Default)]
struct Steps {
    queue: BTreeMap<(u64, u8, usize), Step>,
    added: usize,
}

impl Steps {
    fn add(&mut self, at: u64, step: Step) {
        self.queue.insert((at, step.order(), self.added), step);
        self.added += 1;
    }

    fn next(&mut self) -> Option<(u64, Step)> {
        let ((at, ..), step) = self.queue.pop_first()?;
        Some((at, step))
    }
}

/// The last thing a service did, and who has been told of it.
struct Doing {
    what: Arc<str>,
    at: u64,
    told: BTreeSet<MachineId>,
}

/// What a message told its receiver.
struct Told {
    from: MachineId,
    said: Arc<str>,
    sent: u64,
}

/// What a message says.
struct Words {
    /// Without the parts that differ each time.
    name: String,
    text: String,
}

impl Words {
    /// The request or status line of an HTTP/1 message beginning with `head`,
    /// which may end before the line does.
    fn of_message(head: &[u8]) -> Option<Self> {
        let line = head.split(|&byte| byte == b'\r').next()?;
        let line = std::str::from_utf8(line).ok()?;
        let (first, rest) = line.split_once(' ')?;
        let request = matches!(
            first,
            "GET" | "HEAD" | "POST" | "PUT" | "DELETE" | "PATCH" | "OPTIONS"
        ) && rest.starts_with('/');
        if !request && !first.starts_with("HTTP/1.") {
            return None;
        }
        // Every request ends in the version, and every response begins with it.
        let text = if request {
            line.rsplit_once(" HTTP/1.").map_or(line, |(line, _)| line)
        } else {
            rest
        };
        // A status is a different answer for each number.
        let name = if request {
            normalize_line(text)
        } else {
            text.to_ascii_lowercase()
        };
        let cut = if head.contains(&b'\r') { "" } else { "..." };
        Some(Self {
            name,
            text: format!("{text}{cut}"),
        })
    }
}

/// One message and what it connected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub from: MachineId,
    /// What the sender last said, which can be the message itself.
    pub said: Arc<str>,
    pub sent: Timestamp,
    pub to: MachineId,
    /// What the receiver said next, and when; none if the message was lost.
    pub then: Option<(Arc<str>, Timestamp)>,
}

/// The kind of service `name` is one of: its name without the number or letter
/// that tells members apart.
pub(crate) fn service_kind(name: &str) -> &str {
    kind(name)
}

/// The kind of service `name` is one of: its name without the number or letter
/// that tells members apart.
fn kind(name: &str) -> &str {
    let separators = ['-', '_', '.'];
    let numbered = name.trim_end_matches(|c: char| c.is_ascii_digit());
    let stem = match name.rsplit_once(separators) {
        Some((stem, last)) if last.len() == 1 && last.is_ascii() => stem,
        _ => numbered.trim_end_matches(separators),
    };
    if stem.is_empty() {
        name
    } else {
        stem
    }
}

/// What a machine is called, given every machine's name in order.
fn name(names: &[String], machine: MachineId) -> &str {
    names.get(machine.index()).map_or("?", String::as_str)
}

impl Link {
    fn between(&self, from: &str, to: &str) -> String {
        let mut text = format!("{from} `{}` -> {to} ", self.said);
        let _ = match &self.then {
            Some((then, _)) => write!(text, "`{then}`"),
            None => write!(text, "never told"),
        };
        text
    }

    /// The link between kinds of service.
    pub fn by_kind(&self, names: &[String]) -> String {
        self.between(kind(name(names, self.from)), kind(name(names, self.to)))
    }

    /// The link between these two machines.
    pub fn by_member(&self, names: &[String]) -> String {
        self.between(name(names, self.from), name(names, self.to))
    }
}

/// One message that can be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub from: MachineId,
    pub to: MachineId,
    pub sent: Timestamp,
    /// When it is due there, which can be after the run ended. None if it was
    /// lost.
    pub arrives: Option<Timestamp>,
    /// Ends in `...` if the rest of its first line was not recorded.
    pub text: String,
}

/// Every readable message in `frames`, the oracle's too, by when it was sent.
pub fn messages(frames: &[FrameFact]) -> Vec<Message> {
    let undelivered = undelivered(frames);
    let mut messages: Vec<_> = frames
        .iter()
        .filter_map(|frame| {
            Some(Message {
                from: frame.from,
                to: frame.to,
                sent: frame.sent,
                arrives: arrival(frame, &undelivered),
                text: Words::of_message(&frame.head)?.text,
            })
        })
        .collect();
    messages.sort_by_key(|message| message.sent);
    messages
}

/// Frames that reached a machine that was off: sender, receiver and arrival.
type Undelivered = BTreeSet<(MachineId, MachineId, Option<Timestamp>)>;

fn undelivered(frames: &[FrameFact]) -> Undelivered {
    frames
        .iter()
        .filter(|frame| frame.fate == FrameFate::ReceiverDropped)
        .map(|frame| (frame.from, frame.to, frame.due))
        .collect()
}

/// When `frame` arrives, unless it is lost.
fn arrival(frame: &FrameFact, undelivered: &Undelivered) -> Option<Timestamp> {
    let lost = frame.fate != FrameFate::Scheduled
        || frame.reset
        || undelivered.contains(&(frame.from, frame.to, frame.due));
    frame.due.filter(|_| !lost)
}

/// The links among services since record `from`, given the frames sent since,
/// in the order they were completed.
pub fn extract_links(trace: &Trace, from: usize, frames: &[FrameFact]) -> Vec<Link> {
    let mut steps = Steps::default();
    for happening in happenings(trace, from) {
        let Some(machine) = happening.on().filter(|&on| on != MachineId::ORACLE) else {
            continue;
        };
        let at = happening.at.as_nanos();
        match happening.what {
            What::Changed(Transition::Crashed | Transition::Rebooted { .. }) => {
                steps.add(at, Step::Reset(machine));
            }
            What::Changed(_) => {}
            what => {
                if let Some((_, name)) = what.identity() {
                    let what = name.into();
                    steps.add(at, Step::Did { machine, what });
                }
            }
        }
    }
    let undelivered = undelivered(frames);
    for frame in frames {
        let (from, to) = (frame.from, frame.to);
        // Without data it only acknowledges.
        if from == MachineId::ORACLE || frame.head.is_empty() {
            continue;
        }
        let due = arrival(frame, &undelivered).map(|at| at.as_nanos());
        let words = Words::of_message(&frame.head).map(|words| words.name.into());
        let sent = Step::Sent {
            from,
            to,
            words,
            due,
        };
        steps.add(frame.sent.as_nanos(), sent);
    }

    let mut links = Vec::new();
    let mut doing: BTreeMap<MachineId, Doing> = BTreeMap::new();
    let mut heard: BTreeMap<MachineId, BTreeMap<MachineId, (Told, u64)>> = BTreeMap::new();
    while let Some((at, step)) = steps.next() {
        // A message that can be read is also something its sender did.
        let did = match &step {
            Step::Did { machine, what } => Some((*machine, what.clone())),
            Step::Sent {
                from,
                words: Some(words),
                ..
            } => Some((*from, words.clone())),
            _ => None,
        };
        if let Some((machine, what)) = did {
            for (told, when) in heard.remove(&machine).unwrap_or_default().into_values() {
                if at - when <= SOON_NS {
                    let then = Some((what.clone(), Timestamp::from_nanos(at)));
                    links.push(told.link(machine, then));
                }
            }
            let told = BTreeSet::new();
            doing.insert(machine, Doing { what, at, told });
        }
        match step {
            Step::Did { .. } => {}
            // The oracle's part is not followed.
            Step::Sent {
                to: MachineId::ORACLE,
                ..
            } => {}
            Step::Reset(machine) => {
                doing.remove(&machine);
                heard.remove(&machine);
            }
            Step::Sent { from, to, due, .. } => {
                let Some(doing) = doing.get_mut(&from).filter(|d| at - d.at <= SOON_NS) else {
                    continue;
                };
                let told = Told {
                    from,
                    said: doing.what.clone(),
                    sent: at,
                };
                match due {
                    // An earlier one told it, or is about to.
                    _ if doing.told.contains(&to) => {}
                    // One that is lost has told nobody: a retry still can.
                    None => links.push(told.link(to, None)),
                    Some(due) => {
                        doing.told.insert(to);
                        steps.add(due, Step::Arrived { to, told });
                    }
                }
            }
            Step::Arrived { to, told } => {
                heard.entry(to).or_default().insert(told.from, (told, at));
            }
        }
    }
    links
}

impl Told {
    fn link(self, to: MachineId, then: Option<(Arc<str>, Timestamp)>) -> Link {
        Link {
            from: self.from,
            said: self.said,
            sent: Timestamp::from_nanos(self.sent),
            to,
            then,
        }
    }
}

/// The distinct links a search has seen.
#[derive(Clone, Debug, Default)]
pub struct LinkBook {
    /// By kind of service: its number, from zero in the order first seen.
    kinds: BTreeMap<String, usize>,
    members: BTreeSet<String>,
    /// Each of `kinds` by number, as it first appeared: between which members.
    first: Vec<String>,
}

/// The links of one attempt.
#[derive(Clone, Debug, Default)]
pub struct Linked {
    /// The number of each distinct one by kind of service.
    pub all: BTreeSet<usize>,
    /// How many of them no earlier attempt had.
    pub new: usize,
    /// The same, counting each pair of members on its own.
    pub new_members: usize,
}

impl LinkBook {
    pub fn observe(&mut self, links: &[Link], names: &[String]) -> Linked {
        let (known, known_members) = (self.kinds.len(), self.members.len());
        let mut all = BTreeSet::new();
        for link in links {
            let next = self.kinds.len();
            let number = *self.kinds.entry(link.by_kind(names)).or_insert(next);
            let between = link.by_member(names);
            if number == next {
                self.first.push(between.clone());
            }
            all.insert(number);
            self.members.insert(between);
        }
        Linked {
            all,
            new: self.kinds.len() - known,
            new_members: self.members.len() - known_members,
        }
    }

    /// How many distinct links have been seen, which is the next one's number.
    pub(crate) fn known(&self) -> usize {
        self.kinds.len()
    }

    /// The text of those of `links` numbered `first` or later. A search numbers
    /// links as it meets them, so only their text means the same in another.
    pub(crate) fn texts_from(&self, first: usize, links: &BTreeSet<usize>) -> BTreeSet<&str> {
        self.kinds
            .iter()
            .filter(|(_, number)| **number >= first && links.contains(number))
            .map(|(text, _)| text.as_str())
            .collect()
    }

    /// Each distinct link by number: between kinds of service, and between the
    /// members it was first seen between.
    pub fn listed(&self) -> Vec<(&str, &str)> {
        let mut listed = vec![("", ""); self.first.len()];
        for (text, &number) in &self.kinds {
            listed[number] = (text, &self.first[number]);
        }
        listed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_driver::{
        driver::{Cause, Event, EventKind, MachineResponse, Position},
        pv::{Response, Stream},
    };

    const MS: u64 = 1_000_000;

    fn position(at: u64) -> Position {
        Position {
            boundary_index: 0,
            completed_quanta: 0,
            at: Timestamp::from_nanos(at),
        }
    }

    fn event(at: u64, kind: EventKind) -> Event {
        Event {
            sequence: 0,
            position: position(at),
            at: Timestamp::from_nanos(at),
            kind,
        }
    }

    fn said(at: u64, machine: usize, text: &str) -> Event {
        let payload = Response::ApplicationOutput {
            stream: Stream::Stdout,
            bytes: format!("{text}\n").into_bytes(),
        };
        let output = MachineResponse {
            machine: MachineId::at(machine),
            boot: 0,
            at: Timestamp::from_nanos(at),
            payload,
        };
        event(at, EventKind::Output(output))
    }

    fn crashed(at: u64, machine: usize) -> Event {
        let kind = EventKind::Transition {
            machine: MachineId::at(machine),
            boot: 0,
            change: Transition::Crashed,
            cause: Cause::Initial,
        };
        event(at, kind)
    }

    /// One with data, a millisecond on its way.
    fn frame(sent: u64, from: usize, to: usize) -> FrameFact {
        FrameFact {
            position: position(sent),
            from: MachineId::at(from),
            to: MachineId::at(to),
            sent: Timestamp::from_nanos(sent),
            due: Some(Timestamp::from_nanos(sent + MS)),
            bytes: 200,
            head: vec![0; 100],
            reset: false,
            fate: FrameFate::Scheduled,
        }
    }

    fn found(events: Vec<Event>, frames: &[FrameFact]) -> Vec<Link> {
        let mut trace = Trace::default();
        trace.take(events);
        extract_links(&trace, 0, frames)
    }

    fn names() -> Vec<String> {
        ["oracle", "n1", "n2", "n3", "s3-a"]
            .map(str::to_owned)
            .to_vec()
    }

    fn links(events: Vec<Event>, frames: &[FrameFact]) -> BTreeSet<String> {
        let found = found(events, frames);
        found.iter().map(|link| link.by_kind(&names())).collect()
    }

    /// How "one member did `a` and then another `b`", or never heard, reads.
    fn expect(a: &str, b: Option<&str>) -> String {
        match b {
            Some(b) => format!("n `{a}` -> n `{b}`"),
            None => format!("n `{a}` -> n never told"),
        }
    }

    #[test]
    fn a_message_links_the_last_line_before_it_to_the_next_line_after_it() {
        let log = |sender, receiver| {
            vec![
                said(MS, sender, "starting"),
                said(2 * MS, sender, "elected at term 7"),
                said(3 * MS, receiver, "idle"),
                said(5 * MS, receiver, "following"),
                said(6 * MS, receiver, "idle"),
            ]
        };
        let found = links(log(1, 2), &[frame(3 * MS, 1, 2)]);
        let want = expect("elected at term #", Some("following"));
        assert_eq!(found, BTreeSet::from([want]));
        // Which members they were makes no difference.
        assert_eq!(links(log(3, 1), &[frame(3 * MS, 3, 1)]), found);
        // Without the message there is only what each said.
        assert!(links(log(1, 2), &[]).is_empty());
    }

    #[test]
    fn each_peer_is_told_once_and_only_what_was_said_last() {
        let log = vec![
            said(MS, 1, "a"),
            said(4 * MS, 2, "b"),
            said(5 * MS, 3, "c"),
            said(6 * MS, 2, "d"),
        ];
        let frames = [
            frame(2 * MS, 1, 2),
            frame(2 * MS, 1, 3),
            // Still about `a`, which it has been told.
            frame(5 * MS - 1, 1, 2),
        ];
        assert_eq!(
            links(log, &frames),
            BTreeSet::from([expect("a", Some("b")), expect("a", Some("c"))])
        );
    }

    #[test]
    fn a_lost_message_is_its_own_link_until_a_retry_arrives() {
        let log = || vec![said(MS, 1, "a"), said(9 * MS, 2, "b")];
        let cut = FrameFact {
            due: None,
            fate: FrameFate::PartitionDropped,
            ..frame(2 * MS, 1, 2)
        };
        let lost = expect("a", None);
        assert_eq!(
            links(log(), std::slice::from_ref(&cut)),
            BTreeSet::from([lost.clone()])
        );
        assert_eq!(
            links(log(), &[cut, frame(4 * MS, 1, 2)]),
            BTreeSet::from([lost.clone(), expect("a", Some("b"))])
        );
        // Losing the rest of what was said does not take back what arrived.
        let rest = FrameFact {
            due: None,
            fate: FrameFate::LossDropped,
            ..frame(3 * MS, 1, 2)
        };
        assert_eq!(
            links(log(), &[frame(2 * MS, 1, 2), rest]),
            BTreeSet::from([expect("a", Some("b"))])
        );
        // One that reached a machine that was off arrived nowhere either.
        let sent = frame(2 * MS, 1, 2);
        let refused = FrameFact {
            fate: FrameFate::ReceiverDropped,
            ..sent.clone()
        };
        assert_eq!(
            links(log(), &[sent, refused]),
            BTreeSet::from([lost.clone()])
        );
    }

    #[test]
    fn nothing_is_linked_by_what_cannot_have_carried_it() {
        let log = || vec![said(MS, 1, "a"), said(5 * MS, 2, "b")];
        let acknowledgement = FrameFact {
            head: Vec::new(),
            ..frame(2 * MS, 1, 2)
        };
        assert!(links(log(), &[acknowledgement]).is_empty());
        // Long after the line, or long before the answer.
        let late = vec![said(MS, 1, "a"), said(MS + 2 * SOON_NS, 2, "b")];
        assert!(links(late.clone(), &[frame(2 * MS, 1, 2)]).is_empty());
        assert!(links(late, &[frame(2 * SOON_NS - MS, 1, 2)]).is_empty());
        // The boot that heard it never said anything more.
        let mut log = log();
        log.insert(1, crashed(4 * MS, 2));
        assert!(links(log, &[frame(2 * MS, 1, 2)]).is_empty());
        // The oracle is no service.
        let asked = vec![said(MS, 0, "a"), said(5 * MS, 2, "b")];
        assert!(links(asked, &[frame(2 * MS, 0, 2)]).is_empty());
    }

    #[test]
    fn members_of_one_kind_make_one_link_and_other_kinds_another() {
        let between = |from, to| {
            let log = vec![said(MS, from, "ready"), said(5 * MS, to, "ready")];
            found(log, &[frame(2 * MS, from, to)])
        };
        let mut book = LinkBook::default();
        let first = book.observe(&between(1, 2), &names());
        assert_eq!((first.new, first.new_members), (1, 1));
        let peer = book.observe(&between(3, 1), &names());
        assert_eq!((peer.new, peer.new_members), (0, 1));
        assert_eq!(peer.all, first.all);
        let store = book.observe(&between(1, 4), &names());
        assert_eq!((store.new, store.new_members), (1, 1));
        assert_eq!(
            book.listed(),
            [
                ("n `ready` -> n `ready`", "n1 `ready` -> n2 `ready`"),
                ("n `ready` -> s3 `ready`", "n1 `ready` -> s3-a `ready`"),
            ]
        );
    }

    #[test]
    fn a_kind_is_a_name_without_what_tells_its_members_apart() {
        for (name, want) in [
            ("n1", "n"),
            ("etcd-2", "etcd"),
            ("s3-a", "s3"),
            ("sequencer", "sequencer"),
            ("s3", "s"),
            ("7", "7"),
        ] {
            assert_eq!(kind(name), want, "{name}");
        }
    }

    #[test]
    fn a_service_that_logs_nothing_is_heard_in_its_requests_and_answers() {
        let says = |sent, from, to, head: &str| FrameFact {
            head: head.as_bytes().to_vec(),
            ..frame(sent, from, to)
        };
        let lost = FrameFact {
            due: None,
            fate: FrameFate::PartitionDropped,
            ..says(9 * MS, 1, 4, "DELETE /log/slot-9 HTTP/1.1\r\nhost: x\r\n")
        };
        let frames = [
            says(MS, 1, 4, "PUT /log/slot-7?x-id=PutObject HTTP/1.1\r\n"),
            // The rest of the same request says nothing new.
            says(MS + 1, 1, 4, "the body"),
            says(4 * MS, 4, 1, "HTTP/1.1 412 Precondition Failed\r\n"),
            says(6 * MS, 1, 0, "HTTP/1.1 503 Service Unavailable\r\n"),
            lost,
        ];
        let found = found(vec![], &frames);
        let read: Vec<_> = found.iter().map(|link| link.by_kind(&names())).collect();
        assert_eq!(
            read,
            [
                "n `put /log/slot-#?x-id=putobject` -> s3 `412 precondition failed`",
                "s3 `412 precondition failed` -> n `503 service unavailable`",
                "n `delete /log/slot-#` -> s3 never told",
            ]
        );
        // As they were sent, whether or not anything followed.
        let read = messages(&frames);
        let texts: Vec<_> = read.iter().map(|message| &*message.text).collect();
        assert_eq!(
            texts,
            [
                "PUT /log/slot-7?x-id=PutObject",
                "412 Precondition Failed",
                "503 Service Unavailable",
                "DELETE /log/slot-9",
            ]
        );
        assert_eq!(read[3].arrives, None);
        assert_eq!(read[0].arrives, Some(Timestamp::from_nanos(2 * MS)));
    }

    #[test]
    fn a_message_a_reset_replaced_is_lost_and_a_cut_line_says_so() {
        let request = "GET /log/slot-7 HTTP/1.1\r\n";
        let reset = FrameFact {
            head: request.as_bytes().to_vec(),
            reset: true,
            ..frame(MS, 1, 4)
        };
        let cut = FrameFact {
            head: request.as_bytes()[..11].to_vec(),
            ..frame(2 * MS, 1, 4)
        };
        let read = messages(&[reset.clone(), cut]);
        assert_eq!((&*read[0].text, read[0].arrives), ("GET /log/slot-7", None));
        assert_eq!(read[1].text, "GET /log/sl...");
        let links = found(vec![], &[reset]);
        assert_eq!(
            links[0].by_kind(&names()),
            "n `get /log/slot-#` -> s3 never told"
        );
    }
}
