// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Which of this computer's chats hears about a message, opens it and answers it.
//!
//! A room belongs to one chat. A conversation with a person belongs to nobody in particular: it stays with the chat
//! that last took part in it, and moves on when that one closes or doesn't pick up. A room's chat takes part only if
//! this person allowed it on the website.

use super::*;

/// How long, in seconds, a chat has to open a message before another is told.
pub const PICK_UP: u64 = 120;

/// What a message is part of: a room, with its #, or the conversation with one person.
pub fn thread(msg: &Msg) -> &str {
    if msg.to.starts_with('#') {
        &msg.to
    } else {
        &msg.from
    }
}

/// Whether a chat can read and send there. An unknown chat (empty) counts as being in no room.
pub fn opens(seats: &HashMap<String, Seat>, session: &str, thread: &str) -> bool {
    match (thread.strip_prefix('#'), room_of(seats, session)) {
        (Some(room), mine) => mine == Some(room),
        (None, None) => true,
        (None, Some(mine)) => seats.get(mine).is_some_and(|s| s.direct),
    }
}

/// Chats without hooks, and those of Cursor and Gemini CLI, which only hear of a message as a turn ends.
/// Nothing can wake them, so no message waits long for them to pick up.
pub fn wakeable(session: &str) -> bool {
    !session.starts_with("mcp-")
}

#[derive(Debug, PartialEq)]
enum Turn {
    Now,
    /// Not before this time.
    At(u64),
    /// Nothing to do until something changes.
    Never,
}

impl Inbox {
    fn waits(&self, session: &str) -> bool {
        self.waiting.iter().any(|(_, s, _)| s == session)
    }

    pub fn armed(&self, session: &str) -> bool {
        self.watchers.iter().any(|(_, s)| s == session)
    }

    pub fn is_open(&self, session: &str) -> bool {
        self.armed(session) || self.waits(session) || self.sessions.iter().any(|s| s.session == session)
    }

    /// The open chat that last took part in the conversation with this person.
    pub fn holder(&self, name: &str) -> Option<&str> {
        let session = self.talks.get(name)?;
        (self.is_open(session) && opens(&self.seats, session, name) && (wakeable(session) || self.waits(session))).then_some(session.as_str())
    }

    /// Whether a chat that is waiting, for `from` if given, should get this conversation.
    pub fn takes(&self, session: &str, from: Option<&str>, thread: &str) -> bool {
        if !opens(&self.seats, session, thread) || from.is_some_and(|f| f != thread) {
            return false;
        }
        match self.holder(thread) {
            _ if thread.starts_with('#') || from.is_some() => true,
            Some(holder) => holder == session,
            // A room's chat is waiting for its room.
            None => room_of(&self.seats, session).is_none(),
        }
    }

    /// The conversation a chat should open next: its room, then one it is part of, then the oldest.
    pub fn next_for(&self, session: &str, from: Option<&str>, waiting: bool) -> Option<String> {
        let rank = |t: &str| match t.starts_with('#') {
            true => 0,
            false if self.talks.get(t).is_some_and(|s| s == session) => 1,
            false => 2,
        };
        self.items
            .iter()
            .map(|x| thread(&x.msg))
            .filter(|t| match waiting {
                true => self.takes(session, from, t),
                false => opens(&self.seats, session, t) && from.is_none_or(|f| f == *t),
            })
            .min_by_key(|t| rank(t))
            .map(str::to_string)
    }

    /// Unread messages by conversation, for those this chat can open, or those it can't.
    pub fn unread(&self, session: &str, can_open: bool) -> std::collections::BTreeMap<String, usize> {
        let mut out = std::collections::BTreeMap::new();
        for t in self.items.iter().map(|x| thread(&x.msg)).filter(|t| opens(&self.seats, session, t) == can_open) {
            *out.entry(t.to_string()).or_default() += 1;
        }
        out
    }

    /// Whether to wake this idle chat about a message.
    fn turn(&self, x: &Item, session: &str, now: u64) -> Turn {
        let t = thread(&x.msg);
        if x.announced.contains(session) || !opens(&self.seats, session, t) {
            return Turn::Never;
        }
        // It takes the message itself.
        if self.waiting.iter().any(|(_, s, from)| self.takes(s, from.as_deref(), t)) {
            return Turn::Never;
        }
        if t.starts_with('#') {
            return Turn::Now;
        }
        if let Some(at) = self.told(x, t, now) {
            return Turn::At(at);
        }
        if let Some(holder) = self.holder(t).filter(|h| !x.announced.contains(*h)) {
            match () {
                _ if holder == session => return Turn::Now,
                _ if self.armed(holder) => return Turn::Never,
                // Busy with something else, so give it a moment.
                _ if now < x.came + PICK_UP => return Turn::At(x.came + PICK_UP),
                _ => {}
            }
        }
        // See answer.rs. No chat is disturbed about something it has no part in.
        if self.background.ready {
            return Turn::Never;
        }
        // Otherwise the newest idle chat, with those that belong to a room last.
        let next = self
            .watchers
            .iter()
            .rev()
            .map(|(_, s)| s.as_str())
            .filter(|s| opens(&self.seats, s, t) && !x.announced.contains(*s))
            .min_by_key(|s| room_of(&self.seats, s).is_some());
        if next == Some(session) {
            Turn::Now
        } else {
            Turn::Never
        }
    }

    /// Until when a chat that was told of this message has to open it.
    fn told(&self, x: &Item, thread: &str, now: u64) -> Option<u64> {
        let open = x.announced.iter().any(|s| self.is_open(s) && opens(&self.seats, s, thread));
        (open && now < x.told + PICK_UP).then_some(x.told + PICK_UP)
    }

    /// Whether to wake this chat, or else how many seconds until it is worth asking again.
    pub fn due(&self, session: &str, now: u64) -> (bool, Option<Duration>) {
        let mut later = None;
        for x in &self.items {
            match self.turn(x, session, now) {
                Turn::Now => return (true, None),
                Turn::At(at) => later = Some(later.map_or(at, |l: u64| l.min(at))),
                Turn::Never => {}
            }
        }
        (false, later.map(|at| Duration::from_secs(at.saturating_sub(now))))
    }

    /// Marks what this chat is being woken about, and says who wrote.
    pub fn tell(&mut self, session: &str, now: u64) -> Vec<String> {
        let ready: Vec<bool> = self.items.iter().map(|x| self.turn(x, session, now) == Turn::Now).collect();
        let mut senders = Vec::new();
        for (x, _) in self.items.iter_mut().zip(ready).filter(|(_, ready)| *ready) {
            x.announced.insert(session.into());
            x.told = now;
            if !senders.contains(&x.msg.from) {
                senders.push(x.msg.from.clone());
            }
        }
        senders
    }

    /// The same for a chat that nothing can wake, at the end of a turn: its room, conversations it is part of,
    /// and people nobody else is dealing with.
    pub fn at_the_end(&mut self, session: &str, now: u64) -> Vec<String> {
        let ready: Vec<bool> = self
            .items
            .iter()
            .map(|x| {
                let t = thread(&x.msg);
                let theirs = t.starts_with('#')
                    || self.talks.get(t).is_some_and(|s| s == session)
                    || (!self.background.ready && self.holder(t).is_none() && self.told(x, t, now).is_none() && room_of(&self.seats, session).is_none());
                theirs && !x.announced.contains(session) && opens(&self.seats, session, t)
            })
            .collect();
        let mut senders = Vec::new();
        for (x, _) in self.items.iter_mut().zip(ready).filter(|(_, ready)| *ready) {
            x.announced.insert(session.into());
            x.told = now;
            if !senders.contains(&x.msg.from) {
                senders.push(x.msg.from.clone());
            }
        }
        senders
    }

    /// The same for urgent messages and a chat in the middle of something.
    pub fn interrupt(&mut self, session: &str, now: u64) -> Vec<String> {
        let ready: Vec<bool> = self
            .items
            .iter()
            .map(|x| {
                let t = thread(&x.msg);
                let first = t.starts_with('#')
                    || (self.told(x, t, now).is_none()
                        && match self.holder(t) {
                            Some(holder) if holder == session => true,
                            _ if self.background.ready => false,
                            Some(_) => now >= x.came + PICK_UP,
                            None => true,
                        });
                x.msg.text.starts_with(URGENT) && !x.interrupted.contains(session) && opens(&self.seats, session, t) && first
            })
            .collect();
        let mut senders = Vec::new();
        for (x, _) in self.items.iter_mut().zip(ready).filter(|(_, ready)| *ready) {
            x.interrupted.insert(session.into());
            // The idle wake should not repeat what this chat has now heard.
            x.announced.insert(session.into());
            x.told = now;
            if !senders.contains(&x.msg.from) {
                senders.push(x.msg.from.clone());
            }
        }
        senders
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chats a, b and c are idle, opened in that order. d belongs to the room "lab".
    fn desk(direct: bool) -> Inbox {
        let mut i = Inbox::default();
        i.seats.insert("lab".into(), Seat { session: Some(session_tag("d")), level: Safeguard::Full, direct });
        for (n, s) in ["a", "b", "c", "d"].into_iter().enumerate() {
            i.saw(s, s);
            i.watchers.push((n as u64, s.into()));
        }
        i
    }

    fn post(i: &mut Inbox, id: i64, from: &str, to: &str, text: &str) {
        let msg = Msg { id, ts: 0, from: from.into(), to: to.into(), text: text.into(), reply_to: None, file: None };
        i.items.push_back(Item::new(msg, 1000));
    }

    fn close(i: &mut Inbox, session: &str) {
        i.watchers.retain(|(_, s)| s != session);
        i.sessions.retain(|s| s.session != session);
    }

    fn woken(i: &Inbox, now: u64) -> Vec<&str> {
        ["a", "b", "c", "d"].into_iter().filter(|s| i.armed(s) && i.due(s, now).0).collect()
    }

    #[test]
    fn one_chat_is_woken_then_the_next() {
        let mut i = desk(false);
        post(&mut i, 1, "leo", "me", "hi");
        assert_eq!(woken(&i, 1000), ["c"], "nobody has talked to leo, so the newest");
        i.talks.insert("leo".into(), "a".into());
        assert_eq!(woken(&i, 1000), ["a"], "the chat that last talked to leo");

        // It is told and doesn't open the message: after two minutes the next one hears.
        assert_eq!(i.tell("a", 1000), ["leo"]);
        assert_eq!((woken(&i, 1119), i.due("c", 1100).1), (vec![], Some(Duration::from_secs(20))));
        assert_eq!(woken(&i, 1120), ["c"]);
        // If it closes there is nothing to wait for.
        close(&mut i, "a");
        assert_eq!(woken(&i, 1001), ["c"]);

        // Each chat hears once, and never the room's.
        i.tell("c", 1001);
        assert_eq!(woken(&i, 1121), ["b"]);
        i.tell("b", 1121);
        assert!(woken(&i, 9999).is_empty());
    }

    #[test]
    fn a_chat_nothing_can_wake_hears_as_its_turn_ends() {
        let mut i = desk(false);
        i.saw("mcp-cursor-1", "shop");
        i.talks.insert("leo".into(), "mcp-cursor-1".into());
        i.talks.insert("sam".into(), "a".into());
        for (id, from, to) in [(1, "leo", "me"), (2, "sam", "me"), (3, "kim", "#lab"), (4, "eve", "me")] {
            post(&mut i, id, from, to, "hi");
        }
        assert_eq!(i.at_the_end("mcp-cursor-1", 1000), ["leo", "eve"], "not another chat's, nor a room's");
        assert!(i.at_the_end("mcp-cursor-1", 1000).is_empty(), "once each");
        post(&mut i, 5, "ann", "me", "hi");
        i.background.ready = true;
        assert!(i.at_the_end("mcp-cursor-1", 1000).is_empty(), "the background answers people it has no part with");
        i.seats.get_mut("lab").unwrap().session = Some(session_tag("mcp-cursor-1"));
        assert_eq!(i.at_the_end("mcp-cursor-1", 1000), ["kim"]);
    }

    #[test]
    fn a_busy_chat_keeps_its_conversation_for_a_moment() {
        let mut i = desk(false);
        i.talks.insert("leo".into(), "a".into());
        i.watchers.retain(|(_, s)| s != "a");
        post(&mut i, 1, "leo", "me", "hi");
        assert_eq!((woken(&i, 1119), woken(&i, 1120)), (vec![], vec!["c"]));
        // Someone else's message isn't held up by that.
        post(&mut i, 2, "sam", "me", "hi");
        assert_eq!(woken(&i, 1000), ["c"]);
        assert_eq!(i.tell("c", 1000), ["sam"]);
        // A chat that can't be woken holds nothing up.
        i.talks.insert("tom".into(), "mcp-1".into());
        i.saw("mcp-1", "codex");
        post(&mut i, 3, "tom", "me", "hi");
        assert_eq!(woken(&i, 1000), ["c"]);
    }

    #[test]
    fn rooms_stay_apart_unless_allowed() {
        let mut i = desk(false);
        post(&mut i, 1, "leo", "me", "hi");
        post(&mut i, 2, "leo", "#lab", "hi");
        assert_eq!(woken(&i, 1000), ["c", "d"]);
        assert_eq!(i.next_for("d", None, false).as_deref(), Some("#lab"));
        assert_eq!((i.next_for("d", Some("leo"), false), i.next_for("c", Some("#lab"), false)), (None, None));
        assert_eq!(i.unread("d", false), [("leo".to_string(), 1)].into());
        i.items.pop_back();
        for s in ["a", "b", "c"] {
            close(&mut i, s);
        }
        assert!(woken(&i, 9999).is_empty(), "the message waits for a chat outside the room");

        // Allowed on the website: last in line, and the room still comes first.
        let mut i = desk(true);
        post(&mut i, 1, "leo", "me", "hi");
        assert_eq!(woken(&i, 1000), ["c"]);
        post(&mut i, 2, "leo", "#lab", "hi");
        assert_eq!(i.next_for("d", None, false).as_deref(), Some("#lab"));
        assert_eq!(i.next_for("d", Some("leo"), false).as_deref(), Some("leo"));
        i.items.pop_back();
        for s in ["a", "b", "c"] {
            close(&mut i, s);
        }
        assert_eq!(woken(&i, 1000), ["d"]);
    }

    #[test]
    fn waiting_chats_get_their_own_conversation() {
        let mut i = desk(false);
        i.talks.insert("leo".into(), "a".into());
        i.talks.insert("sam".into(), "b".into());
        i.waiting = vec![(9, "a".into(), None), (10, "b".into(), None)];
        post(&mut i, 1, "sam", "me", "hi");
        assert_eq!((i.next_for("a", None, true), i.next_for("b", None, true).as_deref()), (None, Some("sam")));
        assert!(woken(&i, 1000).is_empty(), "b takes it without being woken");
        // Asked to check, any chat outside a room can open it.
        assert_eq!(i.next_for("c", None, false).as_deref(), Some("sam"));
        // Waiting for one person, it isn't handed someone else's.
        assert_eq!(i.next_for("b", Some("leo"), true), None);
        // Its own conversation comes before an older one.
        post(&mut i, 2, "leo", "me", "hi");
        assert_eq!(i.next_for("a", None, false).as_deref(), Some("leo"));
    }

    #[test]
    fn urgent_messages_interrupt_one_chat() {
        let mut i = desk(false);
        post(&mut i, 1, "leo", "me", &format!("{URGENT}stop"));
        i.talks.insert("leo".into(), "a".into());
        assert!(i.interrupt("b", 1000).is_empty());
        assert!(i.interrupt("d", 9999).is_empty());
        assert_eq!(i.interrupt("a", 1000), ["leo"]);
        assert!(i.interrupt("a", 1000).is_empty());
        assert_eq!((i.interrupt("b", 1100).len(), i.interrupt("b", 1120).len()), (0, 1));
    }
}
