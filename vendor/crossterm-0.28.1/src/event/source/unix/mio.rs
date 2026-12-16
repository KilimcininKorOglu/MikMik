use std::{
    collections::VecDeque,
    io,
    os::fd::BorrowedFd,
    time::{Duration, Instant},
};

/// How long a lone `ESC`, or a sequence that cannot be a terminal reply, waits
/// after the last byte for the rest before it is flushed. A writer that sends
/// `ESC`, `[`, `B` as separate chunks (a pty driver, another process, a slow
/// terminal) leaves the parser holding a partial sequence between reads;
/// without the grace it reports Escape and then literal `[`/`B`, so an arrow
/// key dismisses dialogs and types into the prompt.
const ESCAPE_GRACE: Duration = Duration::from_millis(50);
/// How long an unfinished bracketed paste waits after the last byte for its
/// next chunk. Every chunk restarts it; when it runs out the text gathered so
/// far is delivered as a paste, never as keystrokes.
const PASTE_GRACE: Duration = Duration::from_millis(2000);
/// How long a partial terminal reply (CSI parameters, an OSC/DCS/APC payload,
/// an SGR mouse report) is held from its first byte before it is dropped. A
/// flushed `ESC`, `ESC [`, `ESC ]`, `ESC P` or `ESC _` stays this long as a
/// prefix that a late reply, mouse report or paste can still rejoin.
const REPLY_HOLD: Duration = Duration::from_millis(2000);
#[cfg(target_vendor = "apple")]
use std::os::fd::{AsRawFd, RawFd};

use mio::{unix::SourceFd, Events, Interest, Poll, Token};
use signal_hook_mio::v1_0::Signals;

#[cfg(feature = "events")]
use crate::event::sys::Waker;
use crate::event::{
    source::EventSource, sys::unix::parse::parse_event, timeout::PollTimeout, Event, InternalEvent,
    KeyCode, KeyModifiers,
};
use crate::terminal::sys::file_descriptor::{tty_fd, FileDesc};
use rustix::event::{PollFd, PollFlags};
#[cfg(target_vendor = "apple")]
use rustix::event::{fd_set_insert, fd_set_num_elements, select, FdSetElement, FdSetIter, Timespec};

// Tokens to identify file descriptor
const TTY_TOKEN: Token = Token(0);
const SIGNAL_TOKEN: Token = Token(1);
#[cfg(feature = "events")]
const WAKE_TOKEN: Token = Token(2);

// I (@zrzka) wasn't able to read more than 1_022 bytes when testing
// reading on macOS/Linux -> we don't need bigger buffer and 1k of bytes
// is enough.
const TTY_BUFFER_SIZE: usize = 1_024;

pub(crate) struct UnixInternalEventSource {
    poll: Poll,
    events: Events,
    parser: Parser,
    tty_buffer: [u8; TTY_BUFFER_SIZE],
    tty_fd: FileDesc<'static>,
    signals: Signals,
    /// Set when kqueue refused the terminal descriptor; it is then waited on
    /// with select(2) instead.
    #[cfg(target_vendor = "apple")]
    tty_select: Option<SelectTty>,
    #[cfg(feature = "events")]
    waker: Waker,
}

/// Darwin's kqueue rejects `EVFILT_READ` on character devices whose driver
/// has no kqueue support, with `EINVAL`. `/dev/tty`, the indirect
/// controlling-terminal device `tty_fd` opens when stdin is not a terminal,
/// is one of them (and `poll(2)` reports it `POLLNVAL`, being built on
/// kqueue). select(2) reaches the real terminal through the device's select
/// routine, so such a terminal is waited on with select(2) together with the
/// kqueue descriptor, which keeps carrying the signal and waker sources.
#[cfg(target_vendor = "apple")]
struct SelectTty {
    tty: RawFd,
    queue: RawFd,
    nfds: i32,
    set: Vec<FdSetElement>,
}

#[cfg(target_vendor = "apple")]
impl SelectTty {
    fn new(tty: RawFd, queue: RawFd) -> Self {
        let nfds = tty.max(queue) + 1;
        SelectTty {
            tty,
            queue,
            nfds,
            set: vec![FdSetElement::default(); fd_set_num_elements(2, nfds)],
        }
    }

    /// Waits until the terminal, or with `queue` also the kqueue, is readable.
    /// Returns `(terminal readable, kqueue readable)`; both false on timeout.
    fn wait(&mut self, queue: bool, timeout: Option<Duration>) -> io::Result<(bool, bool)> {
        self.set.fill(FdSetElement::default());
        fd_set_insert(&mut self.set, self.tty);
        if queue {
            fd_set_insert(&mut self.set, self.queue);
        }
        let timeout = timeout.map(|timeout| Timespec {
            tv_sec: timeout.as_secs().try_into().unwrap_or(i64::MAX as _),
            tv_nsec: timeout.subsec_nanos() as _,
        });
        let readfds = Some(self.set.as_mut_slice());
        // SAFETY: `set` holds `fd_set_num_elements(2, nfds)` elements, room for
        // every descriptor below `nfds`, and both descriptors stay open for the
        // life of the source.
        let ready = unsafe { select(self.nfds, readfds, None, None, timeout.as_ref()) }?;
        if ready == 0 {
            return Ok((false, false));
        }
        let (mut tty, mut kqueue) = (false, false);
        for fd in FdSetIter::new(&self.set) {
            tty |= fd == self.tty;
            kqueue |= fd == self.queue;
        }
        Ok((tty, kqueue))
    }
}

impl UnixInternalEventSource {
    pub fn new() -> io::Result<Self> {
        UnixInternalEventSource::from_file_descriptor(tty_fd()?)
    }

    pub(crate) fn from_file_descriptor(input_fd: FileDesc<'static>) -> io::Result<Self> {
        let poll = Poll::new()?;
        let registry = poll.registry();

        let tty_raw_fd = input_fd.raw_fd();
        let mut tty_ev = SourceFd(&tty_raw_fd);
        #[cfg(not(target_vendor = "apple"))]
        registry.register(&mut tty_ev, TTY_TOKEN, Interest::READABLE)?;
        #[cfg(target_vendor = "apple")]
        let tty_select = match registry.register(&mut tty_ev, TTY_TOKEN, Interest::READABLE) {
            Ok(()) => None,
            // SAFETY: `input_fd` owns or borrows this descriptor for this call.
            Err(e)
                if e.kind() == io::ErrorKind::InvalidInput
                    && rustix::termios::isatty(unsafe { BorrowedFd::borrow_raw(tty_raw_fd) }) =>
            {
                Some(SelectTty::new(tty_raw_fd, poll.as_raw_fd()))
            }
            Err(e) => return Err(e),
        };

        let mut signals = Signals::new([signal_hook::consts::SIGWINCH])?;
        registry.register(&mut signals, SIGNAL_TOKEN, Interest::READABLE)?;

        #[cfg(feature = "events")]
        let waker = Waker::new(registry, WAKE_TOKEN)?;

        Ok(UnixInternalEventSource {
            poll,
            events: Events::with_capacity(3),
            parser: Parser::default(),
            tty_buffer: [0u8; TTY_BUFFER_SIZE],
            tty_fd: input_fd,
            signals,
            #[cfg(target_vendor = "apple")]
            tty_select,
            #[cfg(feature = "events")]
            waker,
        })
    }

    /// Reads everything the terminal has ready into the parser. The descriptor
    /// may be in blocking mode, so after the first read it is read again only
    /// while a zero-timeout poll(2) reports more input. Taking all of it keeps
    /// edge-triggered readiness from stranding bytes behind a returned event.
    fn read_ready_tty(
        tty_fd: &FileDesc<'static>,
        tty_buffer: &mut [u8; TTY_BUFFER_SIZE],
        parser: &mut Parser,
    ) -> io::Result<()> {
        loop {
            match tty_fd.read(tty_buffer) {
                Ok(0) => return Ok(()),
                Ok(read_count) => {
                    parser.advance(&tty_buffer[..read_count], read_count == TTY_BUFFER_SIZE)
                }
                Err(e) => match e.kind() {
                    io::ErrorKind::WouldBlock => return Ok(()),
                    io::ErrorKind::Interrupted => continue,
                    _ => return Err(e),
                },
            }
            if !Self::tty_readable(tty_fd)? {
                return Ok(());
            }
        }
    }

    /// Whether a read of the terminal would return at once.
    fn tty_readable(tty_fd: &FileDesc<'static>) -> io::Result<bool> {
        // SAFETY: `tty_fd` owns or borrows this descriptor for the life of the
        // source.
        let fd = unsafe { BorrowedFd::borrow_raw(tty_fd.raw_fd()) };
        let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
        loop {
            match rustix::event::poll(&mut fds, 0) {
                Ok(_) => {
                    return Ok(fds[0]
                        .revents()
                        .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR))
                }
                Err(e) if e == rustix::io::Errno::INTR => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// The poll timeout: the caller's, cut short when a held sequence is due
    /// to be flushed sooner.
    fn wait_for(&self, timeout: &PollTimeout) -> Option<Duration> {
        let leftover = timeout.leftover();
        match self.parser.deadline() {
            None => leftover,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                Some(leftover.map_or(left, |leftover| leftover.min(left)))
            }
        }
    }

    /// Reads what select(2) reported on the terminal. The descriptor blocks,
    /// so after the first read it is read again only once a zero-timeout
    /// select(2) reports it readable; an interrupted check is repeated, never
    /// skipped, so a signal cannot lead to a blocking read.
    #[cfg(target_vendor = "apple")]
    fn read_selected_tty(&mut self) -> io::Result<Option<InternalEvent>> {
        let Some(select_tty) = self.tty_select.as_mut() else {
            return Ok(None);
        };
        let mut eof_once = false;
        loop {
            match self.tty_fd.read(&mut self.tty_buffer) {
                // A hung-up terminal stays readable and returns end of file on
                // every read; an end-of-file character typed in canonical mode
                // is consumed by the one read that returns 0.
                Ok(0) if eof_once => {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "terminal input closed"));
                }
                Ok(0) => eof_once = true,
                Ok(read_count) => {
                    eof_once = false;
                    self.parser
                        .advance(&self.tty_buffer[..read_count], read_count == TTY_BUFFER_SIZE);
                    if let Some(event) = self.parser.next() {
                        return Ok(Some(event));
                    }
                }
                Err(e) => match e.kind() {
                    io::ErrorKind::WouldBlock => return Ok(None),
                    // Readiness is checked again below before the next read.
                    io::ErrorKind::Interrupted => {}
                    _ => return Err(e),
                },
            }
            loop {
                match select_tty.wait(false, Some(Duration::ZERO)) {
                    Ok((true, _)) => break,
                    Ok(_) => return Ok(None),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

impl EventSource for UnixInternalEventSource {
    fn pending_escape_key(&self) -> bool {
        self.parser.buffer == b"\x1b"
    }

    fn buffered_text(&mut self, first: char) -> Option<String> {
        self.parser.buffered_text(first)
    }

    fn try_read(&mut self, timeout: Option<Duration>) -> io::Result<Option<InternalEvent>> {
        if let Some(event) = self.parser.next() {
            return Ok(Some(event));
        }

        let timeout = PollTimeout::new(timeout);

        loop {
            if let Some(event) = self.parser.expire(Instant::now()) {
                return Ok(Some(event));
            }
            let wait = self.wait_for(&timeout);
            // With the terminal outside kqueue, select(2) waits for both; the
            // kqueue is then only drained, never waited on.
            #[cfg(target_vendor = "apple")]
            let mut queue_timeout = wait;
            #[cfg(not(target_vendor = "apple"))]
            let queue_timeout = wait;
            #[cfg(target_vendor = "apple")]
            if let Some(select_tty) = self.tty_select.as_mut() {
                let (tty_ready, queue_ready) = match select_tty.wait(true, wait) {
                    Ok(ready) => ready,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                if tty_ready {
                    if let Some(event) = self.read_selected_tty()? {
                        return Ok(Some(event));
                    }
                }
                if !queue_ready {
                    if timeout.elapsed() {
                        return Ok(self.parser.expire(Instant::now()));
                    }
                    continue;
                }
                queue_timeout = Some(Duration::ZERO);
            }

            if let Err(e) = self.poll.poll(&mut self.events, queue_timeout) {
                // Mio will throw an interrupted error in case of cursor position retrieval. We need to retry until it succeeds.
                // Previous versions of Mio (< 0.7) would automatically retry the poll call if it was interrupted (if EINTR was returned).
                // https://docs.rs/mio/0.7.0/mio/struct.Poll.html#notes
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                } else {
                    return Err(e);
                }
            };

            // No readiness events: the caller's timeout or a held sequence's
            // flush deadline came first.
            if self.events.is_empty() {
                if timeout.elapsed() {
                    return Ok(self.parser.expire(Instant::now()));
                }
                continue;
            }

            // A wake ends the read only after the terminal's readiness in
            // the same batch is taken: its readiness is edge-triggered, so
            // input left unread here would not be reported again.
            #[cfg(feature = "events")]
            let mut woken = false;
            for event in self.events.iter() {
                match event.token() {
                    TTY_TOKEN => {
                        if event.is_read_closed() {
                            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "terminal input closed"));
                        }
                        Self::read_ready_tty(&self.tty_fd, &mut self.tty_buffer, &mut self.parser)?;
                        if let Some(event) = self.parser.next() {
                            return Ok(Some(event));
                        }
                    }
                    SIGNAL_TOKEN => {
                        if self.signals.pending().next() == Some(signal_hook::consts::SIGWINCH) {
                            // TODO Should we remove tput?
                            //
                            // This can take a really long time, because terminal::size can
                            // launch new process (tput) and then it parses its output. It's
                            // not a really long time from the absolute time point of view, but
                            // it's a really long time from the mio, async-std/tokio executor, ...
                            // point of view.
                            let new_size = crate::terminal::size()?;
                            return Ok(Some(InternalEvent::Event(Event::Resize(
                                new_size.0, new_size.1,
                            ))));
                        }
                    }
                    #[cfg(feature = "events")]
                    WAKE_TOKEN => woken = true,
                    _ => unreachable!("Synchronize Evented handle registration & token handling"),
                }
            }

            #[cfg(feature = "events")]
            if woken {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "Poll operation was woken up by `Waker::wake`",
                ));
            }

            // Processing above can take some time, check if timeout expired
            if timeout.elapsed() {
                return Ok(self.parser.expire(Instant::now()));
            }
        }
    }

    #[cfg(feature = "events")]
    fn waker(&self) -> Waker {
        self.waker.clone()
    }
}

//
// Following `Parser` structure exists for two reasons:
//
//  * mimic anes Parser interface
//  * move the advancing, parsing, ... stuff out of the `try_read` method
//
#[derive(Debug)]
struct Parser {
    buffer: Vec<u8>,
    internal_events: VecDeque<InternalEvent>,
    /// A timeout may deliver text, but only the closing marker can end a paste.
    paste_end_owed: bool,
    /// When the last chunk of input arrived.
    last_input: Instant,
    /// When the sequence held in `buffer` began.
    started: Instant,
    /// An escape prefix a deadline flushed, and when; input arriving soon
    /// after can still complete it into a reply, mouse report or paste.
    flushed: Option<(Vec<u8>, Instant)>,
    /// `ESC` before a CSI or SS3 key means Alt on that key, as rxvt sends it,
    /// instead of a separate Escape key.
    esc_prefixed_key_is_alt: bool,
}

/// What an unfinished sequence is waiting for, which sets how long it is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// A bracketed paste whose end marker has not arrived.
    Paste,
    /// The start of a terminal reply or mouse report.
    Reply,
    /// A lone `ESC` or any other sequence start.
    Escape,
}

impl Hold {
    fn of(buffer: &[u8]) -> Hold {
        if buffer.starts_with(b"\x1b[200~") {
            Hold::Paste
        } else if partial_reply(buffer) {
            Hold::Reply
        } else {
            Hold::Escape
        }
    }
}

/// An unfinished sequence that can still become a terminal reply or mouse
/// report: an SGR mouse prefix of up to 32 bytes, a numbered OSC, a DCS reply
/// or kitty graphics APC payload of up to 256 bytes, or CSI parameters of up
/// to 64 bytes.
fn partial_reply(buffer: &[u8]) -> bool {
    let Some(rest) = buffer.strip_prefix(b"\x1b") else {
        return false;
    };
    if let Some(mouse) = rest.strip_prefix(b"[<") {
        if mouse.iter().all(|b| b.is_ascii_digit() || *b == b';' || *b == b'-') {
            return buffer.len() <= 32;
        }
    }
    let payload = match rest {
        [b']', digit, ..] => digit.is_ascii_digit(),
        [b'P', next, ..] => b"0123456789>|$+=!".contains(next),
        [b'_', b'G', ..] => true,
        _ => false,
    };
    if payload {
        return buffer.len() <= 256 && !buffer.contains(&0x07);
    }
    let Some(params) = rest.strip_prefix(b"[") else {
        return false;
    };
    if buffer.len() > 64 {
        return false;
    }
    let param = |b: &u8| b.is_ascii_digit() || *b == b':' || *b == b';';
    match params.split_first() {
        Some((first, tail)) if b"<=>?".contains(first) => {
            let digits = tail.iter().take_while(|b| param(b)).count();
            tail[digits..].iter().all(|b| (0x20..=0x2f).contains(b))
        }
        Some(_) => params.iter().all(param),
        None => false,
    }
}

/// Whether the bytes after a second `ESC` start a cursor, editing or function
/// key sequence, which rxvt prefixes with `ESC` for Alt.
fn alt_prefixed_key(rest: &[u8]) -> bool {
    let key = |b: &u8| matches!(b, b'A'..=b'D' | b'F' | b'H' | b'a'..=b'd');
    let digits = |s: &[u8]| s.iter().take_while(|b| b.is_ascii_digit()).count();
    match rest {
        [b'O', last, ..] => key(last),
        [b'[', tail @ ..] => {
            let lead = digits(tail);
            if (1..=2).contains(&lead) {
                let mut at = lead;
                if tail.get(at) == Some(&b';') {
                    let second = digits(&tail[at + 1..]);
                    if (1..=2).contains(&second) {
                        at += 1 + second;
                    }
                }
                if matches!(tail.get(at), Some(b'~' | b'^' | b'$' | b'@')) {
                    return true;
                }
            }
            if let [b'1', b';', modifier @ ..] = tail {
                let width = digits(modifier);
                if (1..=2).contains(&width) && modifier.get(width).is_some_and(key) {
                    return true;
                }
            }
            tail.first().is_some_and(key)
        }
        _ => false,
    }
}

/// Whether input arriving after a flushed escape prefix completes, with that
/// prefix, a paste, a mouse report or a terminal reply rather than keys.
fn rejoins(joined: &[u8]) -> bool {
    if joined.starts_with(b"\x1b[200~") {
        return true;
    }
    let mut buffer = Vec::with_capacity(joined.len());
    for (idx, &byte) in joined.iter().enumerate() {
        buffer.push(byte);
        match parse_event(&buffer, idx + 1 < joined.len()) {
            Ok(Some(InternalEvent::Event(
                Event::Key(_) | Event::FocusGained | Event::FocusLost | Event::Resize(..),
            ))) => return false,
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return false,
        }
    }
    false
}

/// A lone `ESC`, or `ESC` with the introducer of a CSI, OSC, DCS or APC
/// sequence and nothing after it yet.
fn escape_prefix(buffer: &[u8]) -> bool {
    matches!(buffer, [b'\x1b'] | [b'\x1b', b'[' | b']' | b'P' | b'_'])
}

/// rxvt and its variants send Alt on a cursor or editing key as `ESC` before
/// the key's own sequence.
fn rxvt_term(term: Option<&str>) -> bool {
    term.is_some_and(|term| term == "rxvt" || term.starts_with("rxvt-"))
}

/// The key a parse produced, with Alt added.
fn with_alt(parsed: io::Result<Option<InternalEvent>>) -> Option<InternalEvent> {
    match parsed {
        Ok(Some(InternalEvent::Event(Event::Key(mut key)))) => {
            key.modifiers |= KeyModifiers::ALT;
            Some(InternalEvent::Event(Event::Key(key)))
        }
        _ => None,
    }
}

impl Default for Parser {
    fn default() -> Self {
        let now = Instant::now();
        Parser {
            // This buffer is used for -> 1 <- ANSI escape sequence. Are we
            // aware of any ANSI escape sequence that is bigger? Can we make
            // it smaller?
            //
            // Probably not worth spending more time on this as "there's a plan"
            // to use the anes crate parser.
            buffer: Vec::with_capacity(256),
            // TTY_BUFFER_SIZE is 1_024 bytes. How many ANSI escape sequences can
            // fit? What is an average sequence length? Let's guess here
            // and say that the average ANSI escape sequence length is 8 bytes. Thus
            // the buffer size should be 1024/8=128 to avoid additional allocations
            // when processing large amounts of data.
            //
            // There's no need to make it bigger, because when you look at the `try_read`
            // method implementation, all events are consumed before the next TTY_BUFFER
            // is processed -> events pushed.
            internal_events: VecDeque::with_capacity(128),
            paste_end_owed: false,
            last_input: now,
            started: now,
            flushed: None,
            esc_prefixed_key_is_alt: rxvt_term(std::env::var("TERM").ok().as_deref()),
        }
    }
}

impl Parser {
    /// The buffer holds the start of a sequence that still expects bytes.
    fn pending_escape(&self) -> bool {
        !self.paste_end_owed && self.buffer.first() == Some(&b'\x1b')
    }

    /// When the held sequence is flushed if no more input completes it. A
    /// paste and a lone escape wait from the last byte received, so every
    /// chunk restarts the wait; a reply is held from its first byte.
    fn deadline(&self) -> Option<Instant> {
        if !self.pending_escape() {
            return None;
        }
        Some(match Hold::of(&self.buffer) {
            Hold::Paste => self.last_input + PASTE_GRACE,
            Hold::Reply => (self.started + REPLY_HOLD).max(self.last_input + ESCAPE_GRACE),
            Hold::Escape => self.last_input + ESCAPE_GRACE,
        })
    }

    /// Flushes the held sequence once its deadline has passed.
    fn expire(&mut self, now: Instant) -> Option<InternalEvent> {
        if self.deadline()? > now {
            return None;
        }
        self.flush(now)
    }

    /// Ends the held sequence: an unfinished paste is delivered with the text
    /// gathered so far, a partial reply is dropped, a lone `ESC` is the Escape
    /// key and `ESC` before one character is that character with Alt.
    fn flush(&mut self, now: Instant) -> Option<InternalEvent> {
        let event = match Hold::of(&self.buffer) {
            #[cfg(feature = "bracketed-paste")]
            Hold::Paste => {
                const END: &[u8] = b"\x1b[201~";
                let text = &self.buffer[b"\x1b[200~".len()..];
                let suffix = (1..END.len()).rev().find(|&n| text.ends_with(&END[..n])).unwrap_or(0);
                let mut end = text.len() - suffix;
                if let Err(err) = std::str::from_utf8(&text[..end]) {
                    if err.error_len().is_none() {
                        end = err.valid_up_to();
                    }
                }
                let event = (end != 0).then(|| {
                    InternalEvent::Event(Event::Paste(String::from_utf8_lossy(&text[..end]).into_owned()))
                });
                self.buffer.drain(..b"\x1b[200~".len() + end);
                self.paste_end_owed = true;
                return event;
            }
            #[cfg(not(feature = "bracketed-paste"))]
            Hold::Paste => None,
            Hold::Reply => None,
            Hold::Escape => {
                if escape_prefix(&self.buffer) {
                    self.flushed = Some((self.buffer.clone(), now));
                }
                match self.buffer.as_slice() {
                    [b'\x1b'] => Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into()))),
                    [b'\x1b', key] => with_alt(parse_event(&[*key], false)),
                    _ => None,
                }
            }
        };
        self.buffer.clear();
        event
    }

    fn buffered_text(&mut self, first: char) -> Option<String> {
        let mut text = String::new();
        while let Some(InternalEvent::Event(Event::Key(key))) = self.internal_events.front() {
            let Some(ch) = crate::event::plain_char(key) else { break };
            if text.is_empty() {
                text.push(first);
            }
            text.push(ch);
            self.internal_events.pop_front();
        }
        (!text.is_empty()).then_some(text)
    }

    fn advance(&mut self, buffer: &[u8], more: bool) {
        self.advance_at(buffer, more, Instant::now());
    }

    fn advance_at(&mut self, buffer: &[u8], more: bool, now: Instant) {
        self.last_input = now;
        if self.paste_end_owed {
            self.buffer.splice(..0, b"\x1b[200~".iter().copied());
            self.paste_end_owed = false;
        }
        if let Some((prefix, at)) = self.flushed.take() {
            // A fresh sequence already has its own ESC. Replaying the flushed
            // prefix would deliver a second Escape before a mouse report.
            if self.buffer.is_empty()
                && !buffer.starts_with(b"\x1b")
                && now.saturating_duration_since(at) < REPLY_HOLD
            {
                let mut joined = prefix;
                joined.extend_from_slice(buffer);
                if rejoins(&joined) {
                    self.feed(&joined, more, now);
                    return;
                }
            }
        }
        self.feed(buffer, more, now);
    }

    fn feed(&mut self, buffer: &[u8], more: bool, now: Instant) {
        for (idx, byte) in buffer.iter().enumerate() {
            // A second `ESC` ends a lone one as the Escape key and starts a
            // new sequence, unless it opens an rxvt Alt key.
            if self.buffer == [b'\x1b']
                && *byte == b'\x1b'
                && !(self.esc_prefixed_key_is_alt && alt_prefixed_key(&buffer[idx + 1..]))
            {
                self.internal_events
                    .push_back(InternalEvent::Event(Event::Key(KeyCode::Esc.into())));
                self.started = now;
                continue;
            }
            if self.buffer.is_empty() {
                self.started = now;
            }

            self.buffer.push(*byte);

            // An escape prefix at the end of the input waits for the rest of
            // its sequence; its deadline makes it the Escape key or an Alt key.
            let more = idx + 1 < buffer.len() || more || escape_prefix(&self.buffer);

            match parse_event(&self.buffer, more) {
                Ok(Some(ie)) => {
                    self.internal_events.push_back(ie);
                    self.buffer.clear();
                }
                Ok(None) => {
                    // Event can't be parsed, because we don't have enough bytes for
                    // the current sequence. Keep the buffer and process next bytes.
                }
                Err(_) => {
                    // Event can't be parsed (not enough parameters, parameter is not a number, ...).
                    // Clear the buffer and continue with another sequence.
                    self.buffer.clear();
                }
            }
        }
    }
}

impl Iterator for Parser {
    type Item = InternalEvent;

    fn next(&mut self) -> Option<Self::Item> {
        self.internal_events.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parser(rxvt: bool) -> (Parser, Instant) {
        let mut parser = Parser::default();
        parser.esc_prefixed_key_is_alt = rxvt;
        (parser, Instant::now())
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> InternalEvent {
        InternalEvent::Event(Event::Key(crate::event::KeyEvent::new(code, modifiers)))
    }

    fn drain(parser: &mut Parser) -> Vec<InternalEvent> {
        parser.by_ref().collect()
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn chunked_paste_waits_two_seconds_from_each_chunk() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b[200~first line\r", false, start);
        assert!(drain(&mut parser).is_empty());
        assert_eq!(parser.deadline(), Some(start + ms(2000)));
        parser.advance_at(b"second line\r", false, start + ms(1500));
        assert!(drain(&mut parser).is_empty());
        assert_eq!(parser.deadline(), Some(start + ms(3500)));
        assert_eq!(parser.expire(start + ms(3499)), None);
        parser.advance_at(b"third\x1b[201~", false, start + ms(3000));
        assert_eq!(
            drain(&mut parser),
            vec![InternalEvent::Event(Event::Paste(
                "first line\rsecond line\rthird".to_string()
            ))]
        );
        assert_eq!(parser.deadline(), None);
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn stalled_paste_is_delivered_as_paste_not_keys() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b[200~echo one\recho two\r", false, start);
        parser.advance_at(b"echo three", false, start + ms(40));
        assert!(drain(&mut parser).is_empty());
        assert_eq!(parser.expire(start + ms(2039)), None);
        assert_eq!(
            parser.expire(start + ms(2040)),
            Some(InternalEvent::Event(Event::Paste(
                "echo one\recho two\recho three".to_string()
            )))
        );
        assert!(parser.buffer.is_empty());
        assert!(drain(&mut parser).is_empty());
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn stalled_paste_keeps_late_enters_inside_the_paste() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b[200~one\r\xe6", false, start);
        assert_eq!(parser.expire(start + ms(2100)), Some(InternalEvent::Event(Event::Paste("one\r".into()))));
        parser.advance_at(b"\x9d\xb1\rtwo\r\x1b[20", false, start + ms(4000));
        assert_eq!(parser.expire(start + ms(6100)), Some(InternalEvent::Event(Event::Paste("東\rtwo\r".into()))));
        assert_eq!(parser.deadline(), None);
        parser.advance_at(b"1~\r", false, start + ms(8000));
        assert_eq!(parser.next(), Some(InternalEvent::Event(Event::Paste(String::new()))));
        assert_eq!(drain(&mut parser), vec![key(KeyCode::Enter, KeyModifiers::NONE)]);
    }

    #[test]
    fn buffered_text_stops_before_shortcuts_and_navigation() {
        let (mut parser, start) = parser(false);
        parser.advance_at(" n:東京\x15?A\x1b[D ".as_bytes(), false, start);
        assert_eq!(parser.next(), Some(key(KeyCode::Char(' '), KeyModifiers::NONE)));
        assert_eq!(parser.buffered_text(' ').as_deref(), Some(" n:東京"));
        assert_eq!(parser.next(), Some(key(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        assert_eq!(parser.next(), Some(key(KeyCode::Char('?'), KeyModifiers::NONE)));
        assert_eq!(parser.buffered_text('?').as_deref(), Some("?A"));
        assert_eq!(parser.next(), Some(key(KeyCode::Left, KeyModifiers::NONE)));
        assert_eq!(parser.next(), Some(key(KeyCode::Char(' '), KeyModifiers::NONE)));
        assert_eq!(parser.buffered_text(' '), None);
    }

    #[test]
    fn empty_stalled_paste_delivers_nothing() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b[200~", false, start);
        assert_eq!(parser.expire(start + ms(2000)), None);
        assert!(parser.buffer.is_empty());
    }

    #[test]
    fn lone_escape_waits_fifty_milliseconds() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b", false, start);
        assert!(drain(&mut parser).is_empty());
        assert_eq!(parser.expire(start + ms(49)), None);
        assert_eq!(
            parser.expire(start + ms(50)),
            Some(key(KeyCode::Esc, KeyModifiers::NONE))
        );
    }

    #[test]
    fn split_arrow_within_grace_is_one_key() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b", false, start);
        parser.advance_at(b"[B", false, start + ms(45));
        assert_eq!(drain(&mut parser), vec![key(KeyCode::Down, KeyModifiers::NONE)]);
        assert_eq!(parser.deadline(), None);
    }

    #[test]
    fn escape_escape_arrow_is_escape_then_arrow() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b\x1b[A", false, start);
        assert_eq!(
            drain(&mut parser),
            vec![key(KeyCode::Esc, KeyModifiers::NONE), key(KeyCode::Up, KeyModifiers::NONE)]
        );
    }

    #[test]
    fn escape_escape_is_two_escapes() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b\x1b", false, start);
        assert_eq!(drain(&mut parser), vec![key(KeyCode::Esc, KeyModifiers::NONE)]);
        assert_eq!(
            parser.expire(start + ms(50)),
            Some(key(KeyCode::Esc, KeyModifiers::NONE))
        );
    }

    #[test]
    fn rxvt_escape_prefixed_arrow_is_alt_arrow() {
        let (mut parser, start) = parser(true);
        parser.advance_at(b"\x1b\x1b[A\x1b\x1b[3~\x1b\x1bOC", false, start);
        assert_eq!(
            drain(&mut parser),
            vec![
                key(KeyCode::Up, KeyModifiers::ALT),
                key(KeyCode::Delete, KeyModifiers::ALT),
                key(KeyCode::Right, KeyModifiers::ALT),
            ]
        );
        parser.advance_at(b"\x1b\x1bx", false, start);
        assert_eq!(
            drain(&mut parser),
            vec![key(KeyCode::Esc, KeyModifiers::NONE), key(KeyCode::Char('x'), KeyModifiers::ALT)]
        );
    }

    #[test]
    fn rxvt_key_lookahead_matches_cursor_and_editing_keys() {
        assert!(alt_prefixed_key(b"[A"));
        assert!(alt_prefixed_key(b"[1;5C"));
        assert!(alt_prefixed_key(b"[3~"));
        assert!(alt_prefixed_key(b"[15;2~"));
        assert!(alt_prefixed_key(b"[2^"));
        assert!(alt_prefixed_key(b"Ob"));
        assert!(!alt_prefixed_key(b"[123~"));
        assert!(!alt_prefixed_key(b"[200~"));
        assert!(!alt_prefixed_key(b"[<0;1;1M"));
        assert!(!alt_prefixed_key(b"x"));
        assert!(!alt_prefixed_key(b""));
    }

    #[test]
    fn partial_reply_is_held_two_seconds_from_its_first_byte() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b[?1;", false, start);
        parser.advance_at(b"2", false, start + ms(1990));
        assert_eq!(parser.deadline(), Some(start + ms(2040)));
        parser.advance_at(b"$y", false, start + ms(1995));
        assert_eq!(drain(&mut parser), vec![InternalEvent::Event(Event::ModeReport(1, 2))]);

        parser.advance_at(b"\x1b]11;rgb:1e1e/", false, start);
        assert_eq!(parser.expire(start + ms(1999)), None);
        assert_eq!(parser.expire(start + ms(2000)), None);
        assert!(parser.buffer.is_empty());
        assert!(drain(&mut parser).is_empty());
    }

    #[test]
    fn partial_reply_shapes() {
        assert!(partial_reply(b"\x1b[<0;12"));
        assert!(partial_reply(b"\x1b[?2026;"));
        assert!(partial_reply(b"\x1b[12;3"));
        assert!(partial_reply(b"\x1b]11;rgb"));
        assert!(partial_reply(b"\x1bP>|xterm"));
        assert!(partial_reply(b"\x1b_Gi=1"));
        assert!(!partial_reply(b"\x1b["));
        assert!(!partial_reply(b"\x1b]"));
        assert!(!partial_reply(b"\x1bP"));
        assert!(!partial_reply(b"\x1b"));
        assert!(!partial_reply(b"\x1b]11;rgb\x07"));
        let mut long = b"\x1b[".to_vec();
        long.extend(std::iter::repeat(b'1').take(63));
        assert!(!partial_reply(&long));
    }

    #[test]
    fn flushed_prefix_is_alt_key_and_rejoins_a_late_mouse_report() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b[", false, start);
        assert_eq!(
            parser.expire(start + ms(50)),
            Some(key(KeyCode::Char('['), KeyModifiers::ALT))
        );
        parser.advance_at(b"<0;5;7M", false, start + ms(300));
        let events = drain(&mut parser);
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], InternalEvent::Event(Event::Mouse(_))));
    }

    #[test]
    fn moving_after_escape_does_not_send_another_escape() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b", false, start);
        assert_eq!(parser.expire(start + ms(50)), Some(key(KeyCode::Esc, KeyModifiers::NONE)));
        parser.advance_at(b"\x1b[<35;10;10M", false, start + ms(140));
        assert!(matches!(parser.next(), Some(InternalEvent::Event(Event::Mouse(mouse)))
            if mouse.kind == crate::event::MouseEventKind::Moved && (mouse.column, mouse.row) == (9, 9)));
        assert_eq!(parser.next(), None);
    }

    #[test]
    fn flushed_prefix_does_not_rejoin_keys_or_stale_input() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1b", false, start);
        assert!(parser.expire(start + ms(50)).is_some());
        parser.advance_at(b"[A", false, start + ms(100));
        assert_eq!(
            drain(&mut parser),
            vec![
                key(KeyCode::Char('['), KeyModifiers::NONE),
                key(KeyCode::Char('A'), KeyModifiers::SHIFT),
            ]
        );

        parser.advance_at(b"\x1b[", false, start);
        assert!(parser.expire(start + ms(50)).is_some());
        parser.advance_at(b"<0;5;7M", false, start + ms(2050));
        assert!(!drain(&mut parser)
            .iter()
            .any(|event| matches!(event, InternalEvent::Event(Event::Mouse(_)))));
    }

    #[test]
    fn escape_then_one_byte_flushes_as_alt_key() {
        let (mut parser, start) = parser(false);
        parser.advance_at(b"\x1bO", false, start);
        assert_eq!(
            parser.expire(start + ms(50)),
            Some(key(KeyCode::Char('O'), KeyModifiers::ALT | KeyModifiers::SHIFT))
        );
    }
}
