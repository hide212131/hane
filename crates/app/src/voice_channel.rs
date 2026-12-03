//! Control channel for the voice composition (Windows).
//!
//! The standalone whisparrot owns the hotkey. When the focused window is Hane
//! it tells Hane to start or stop a recording over a local named pipe instead
//! of dictating by itself. Each connection carries one request and one reply,
//! both one line of UTF-8 JSON:
//!
//! ```text
//! -> {"command":"toggle"}
//! <- {"result":"started"} | {"result":"stopped"} | {"result":"error"}
//! ```
//!
//! The channel listens only while voice composition is on (the editor switches
//! it through [`VoiceChannelController`]). A request is run on the GPUI thread
//! by the same command as `F7`, so the two cannot disagree. The decoding, the
//! reply and the listen / stop lifecycle do not depend on the OS; only the pipe
//! itself does.

use hane_link::transport::{BoxListener, Connection, Deadlined, Listener, SLICE};
use hane_ui::{VoiceChannelController, VoiceToggle};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The short name of the pipe, `\\.\pipe\hane-voice-control`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const PIPE_NAME: &str = "hane-voice-control";

/// A request line longer than this is not one of ours.
const MAX_LINE: usize = 1024;
/// How long a client may take to send its line and read the reply.
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the editor may take to answer a request.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// The answer to one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Started,
    Stopped,
    Error,
}

impl From<VoiceToggle> for Reply {
    fn from(toggle: VoiceToggle) -> Self {
        match toggle {
            VoiceToggle::Started => Self::Started,
            VoiceToggle::Stopped => Self::Stopped,
            VoiceToggle::Error => Self::Error,
        }
    }
}

impl Reply {
    /// The reply line, newline included.
    fn line(self) -> &'static str {
        match self {
            Self::Started => "{\"result\":\"started\"}\n",
            Self::Stopped => "{\"result\":\"stopped\"}\n",
            Self::Error => "{\"result\":\"error\"}\n",
        }
    }
}

/// Whether `line` is the one request there is: a JSON object whose `command`
/// is `"toggle"`. Anything else (not JSON, another command) is not served.
fn is_toggle_request(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line)
        .ok()
        .is_some_and(|value| value.get("command").and_then(|command| command.as_str()) == Some("toggle"))
}

/// Reads one request line (without its newline). `None` when the client closed
/// before sending anything, was too slow, or sent more than [`MAX_LINE`] bytes
/// without ending the line; the connection is then closed without a reply. A
/// final line without a newline counts when the client closes its end.
fn read_line(reader: &mut impl Read) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return (!line.is_empty()).then_some(line),
            Ok(_) if byte[0] == b'\n' => return Some(line),
            Ok(_) => {
                if line.len() >= MAX_LINE {
                    return None;
                }
                line.push(byte[0]);
            }
            Err(_) => return None,
        }
    }
}

/// Runs a toggle somewhere that can answer it, giving up when `stopping` is
/// set or the editor takes too long. Returns what the editor made of it.
type Toggle = dyn Fn(&AtomicBool) -> Reply + Send + Sync;

/// Serves one connection: reads the request, asks `toggle` once for a valid
/// one, writes the reply. A request that cannot be read gets no reply; one
/// that can be read but is not a toggle gets `error`.
fn serve<C: Connection>(connection: &mut C, stopping: &AtomicBool, toggle: &Toggle) {
    let deadline = Instant::now() + IO_TIMEOUT;
    let line = {
        let mut reader = Deadlined::new(connection, deadline, stopping);
        read_line(&mut reader)
    };
    let Some(line) = line else {
        return;
    };
    let reply = if is_toggle_request(&line) {
        toggle(stopping)
    } else {
        Reply::Error
    };
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut writer = Deadlined::new(connection, deadline, stopping);
    let _ = writer.write_all(reply.line().as_bytes());
}

struct Running {
    stopping: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

type ListenerFactory = dyn Fn() -> io::Result<BoxListener> + Send + Sync;

/// The channel: listens while switched on, answers one request at a time.
pub struct VoiceChannel {
    listener: Box<ListenerFactory>,
    toggle: Arc<Toggle>,
    running: Mutex<Option<Running>>,
}

impl VoiceChannel {
    pub fn new(
        listener: impl Fn() -> io::Result<BoxListener> + Send + Sync + 'static,
        toggle: impl Fn(&AtomicBool) -> Reply + Send + Sync + 'static,
    ) -> Self {
        Self {
            listener: Box::new(listener),
            toggle: Arc::new(toggle),
            running: Mutex::new(None),
        }
    }

    fn running(&self) -> std::sync::MutexGuard<'_, Option<Running>> {
        self.running.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn start(&self) -> Result<(), String> {
        let mut running = self.running();
        if running.is_some() {
            return Ok(());
        }
        // Created here, not on the thread, so a name already taken is reported.
        let mut listener = (self.listener)().map_err(|error| error.to_string())?;
        let stopping = Arc::new(AtomicBool::new(false));
        let toggle = Arc::clone(&self.toggle);
        let flag = Arc::clone(&stopping);
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept(SLICE) {
                    Ok(Some(mut connection)) => serve(&mut connection, &flag, &*toggle),
                    Ok(None) => {}
                    // A failed accept must not end the channel; look again.
                    Err(_) => std::thread::sleep(SLICE),
                }
            }
        });
        *running = Some(Running { stopping, thread });
        Ok(())
    }

    fn stop(&self) {
        let running = self.running().take();
        if let Some(running) = running {
            running.stopping.store(true, Ordering::Release);
            let _ = running.thread.join();
        }
    }
}

impl VoiceChannelController for VoiceChannel {
    fn set_listening(&self, listening: bool) -> Result<(), String> {
        if listening {
            self.start()
        } else {
            self.stop();
            Ok(())
        }
    }
}

/// A request waiting for the GPUI thread.
pub struct ToggleRequest {
    reply: SyncSender<Reply>,
    /// Set when the connection gave up waiting; the editor must then not act.
    abandoned: Arc<AtomicBool>,
}

impl ToggleRequest {
    pub fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }

    pub fn answer(self, reply: Reply) {
        let _ = self.reply.send(reply);
    }
}

/// How many requests may wait for the GPUI thread before new ones get `error`.
const QUEUE_CAPACITY: usize = 4;

/// A toggle that hands the request to `queue` and waits for the answer.
fn queued_toggle(
    queue: async_channel::Sender<ToggleRequest>,
) -> impl Fn(&AtomicBool) -> Reply + Send + Sync + 'static {
    move |stopping| {
        let (reply, answer) = mpsc::sync_channel(1);
        let abandoned = Arc::new(AtomicBool::new(false));
        let request = ToggleRequest {
            reply,
            abandoned: Arc::clone(&abandoned),
        };
        if queue.try_send(request).is_err() {
            return Reply::Error;
        }
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            match answer.recv_timeout(Duration::from_millis(50)) {
                Ok(reply) => return reply,
                Err(RecvTimeoutError::Timeout)
                    if !stopping.load(Ordering::Acquire) && Instant::now() < deadline => {}
                Err(_) => {
                    abandoned.store(true, Ordering::Release);
                    return Reply::Error;
                }
            }
        }
    }
}

/// The channel and the queue its requests arrive on.
#[cfg(target_os = "windows")]
pub fn prepare() -> (Arc<VoiceChannel>, async_channel::Receiver<ToggleRequest>) {
    let (sender, receiver) = async_channel::bounded(QUEUE_CAPACITY);
    let channel = VoiceChannel::new(
        || hane_link::windows::PipeListener::create(PIPE_NAME).map(BoxListener::new),
        queued_toggle(sender),
    );
    (Arc::new(channel), receiver)
}

/// Gives the window its channel switch (which starts listening at once when
/// voice composition is already on), runs the requests on the GPUI thread and
/// stops listening when the application quits.
#[cfg(target_os = "windows")]
pub fn start(cx: &mut gpui::App, window: gpui::WindowHandle<hane_ui::EditorView>) {
    let (channel, requests) = prepare();
    let controller: Arc<dyn VoiceChannelController> = channel.clone();
    let _ = window.update(cx, |view, _window, _cx| {
        view.attach_voice_channel(Some(controller));
    });
    cx.spawn(async move |cx: &mut gpui::AsyncApp| {
        while let Ok(request) = requests.recv().await {
            if request.is_abandoned() {
                continue;
            }
            let reply = window
                .update(cx, |view, _window, cx| view.voice_channel_toggle(cx).into())
                .unwrap_or(Reply::Error);
            request.answer(reply);
        }
    })
    .detach();
    cx.on_app_quit(move |_| {
        channel.stop();
        async {}
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use hane_link::testing::{MemoryConnection, MemoryConnector, listener};
    use std::sync::atomic::AtomicUsize;

    fn reply_of(client: &mut MemoryConnection) -> Option<String> {
        let mut bytes = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            match client.read_timeout(&mut buf, Duration::from_secs(3)) {
                Ok(0) => break,
                Ok(read) => bytes.extend_from_slice(&buf[..read]),
                Err(_) => return None,
            }
            if bytes.ends_with(b"\n") {
                break;
            }
        }
        (!bytes.is_empty()).then(|| String::from_utf8(bytes).unwrap())
    }

    /// A channel whose toggle alternates started / stopped and counts calls.
    fn fake_channel() -> (VoiceChannel, MemoryConnector, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let (memory, connector) = listener();
        let memory = Mutex::new(Some(memory));
        let listens = Arc::new(AtomicUsize::new(0));
        let toggles = Arc::new(AtomicUsize::new(0));
        let channel = VoiceChannel::new(
            {
                let listens = Arc::clone(&listens);
                move || {
                    listens.fetch_add(1, Ordering::SeqCst);
                    memory
                        .lock()
                        .unwrap()
                        .take()
                        .map(BoxListener::new)
                        .ok_or_else(|| io::Error::other("already listening once"))
                }
            },
            {
                let toggles = Arc::clone(&toggles);
                move |_| {
                    if toggles.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                        Reply::Started
                    } else {
                        Reply::Stopped
                    }
                }
            },
        );
        (channel, connector, listens, toggles)
    }

    fn send(connector: &MemoryConnector, request: &[u8]) -> Option<String> {
        let mut client = connector.connect();
        client.send(request).unwrap();
        reply_of(&mut client)
    }

    #[test]
    fn only_a_toggle_command_is_a_request() {
        assert!(is_toggle_request(br#"{"command":"toggle"}"#));
        assert!(is_toggle_request(br#"{"command":"toggle","extra":1}"#));
        assert!(!is_toggle_request(br#"{"command":"start"}"#));
        assert!(!is_toggle_request(br#"{"command":1}"#));
        assert!(!is_toggle_request(br#"{}"#));
        assert!(!is_toggle_request(br#"["toggle"]"#));
        assert!(!is_toggle_request(b"toggle"));
        assert!(!is_toggle_request(b""));
        assert!(!is_toggle_request(&[0xff, 0xfe, 0x00]));
    }

    #[test]
    fn replies_are_one_json_line_each() {
        for (reply, text) in [
            (Reply::Started, "started"),
            (Reply::Stopped, "stopped"),
            (Reply::Error, "error"),
        ] {
            let parsed: serde_json::Value = serde_json::from_str(reply.line().trim_end()).unwrap();
            assert_eq!(parsed["result"], text);
            assert!(reply.line().ends_with('\n'));
            assert_eq!(reply.line().matches('\n').count(), 1);
        }
        assert_eq!(Reply::from(VoiceToggle::Started), Reply::Started);
        assert_eq!(Reply::from(VoiceToggle::Stopped), Reply::Stopped);
        assert_eq!(Reply::from(VoiceToggle::Error), Reply::Error);
    }

    #[test]
    fn a_request_line_is_bounded_and_ends_at_the_newline() {
        let mut ok: &[u8] = b"{\"command\":\"toggle\"}\nrest";
        assert_eq!(read_line(&mut ok).unwrap(), br#"{"command":"toggle"}"#);
        let mut unterminated: &[u8] = b"{\"command\":\"toggle\"}";
        assert!(read_line(&mut unterminated).is_some());
        let mut empty: &[u8] = b"";
        assert!(read_line(&mut empty).is_none());
        let long = vec![b'a'; MAX_LINE + 10];
        assert!(read_line(&mut long.as_slice()).is_none());
    }

    #[test]
    fn toggles_are_answered_one_line_each_and_bad_requests_do_not_stop_listening() {
        let (channel, connector, _, toggles) = fake_channel();
        channel.set_listening(true).unwrap();
        assert_eq!(send(&connector, b"{\"command\":\"toggle\"}\n").as_deref(), Some("{\"result\":\"started\"}\n"));
        assert_eq!(send(&connector, b"{\"command\":\"toggle\"}\n").as_deref(), Some("{\"result\":\"stopped\"}\n"));
        // Not JSON, another command, binary noise and an oversized line: the
        // editor is not asked, and the next good request still works.
        assert_eq!(send(&connector, b"toggle\n").as_deref(), Some("{\"result\":\"error\"}\n"));
        assert_eq!(send(&connector, b"{\"command\":\"quit\"}\n").as_deref(), Some("{\"result\":\"error\"}\n"));
        assert_eq!(send(&connector, &[0xff, 0xfe, b'\n']).as_deref(), Some("{\"result\":\"error\"}\n"));
        assert_eq!(send(&connector, &vec![b'x'; MAX_LINE * 2]), None);
        // A client that connects and leaves without a word.
        drop(connector.connect());
        assert_eq!(toggles.load(Ordering::SeqCst), 2);
        assert_eq!(send(&connector, b"{\"command\":\"toggle\"}\n").as_deref(), Some("{\"result\":\"started\"}\n"));
        channel.set_listening(false).unwrap();
    }

    #[test]
    fn it_listens_only_between_switch_on_and_switch_off() {
        let (channel, connector, listens, toggles) = fake_channel();
        // Not switched on: nobody accepts the connection.
        let mut early = connector.connect();
        early.send(b"{\"command\":\"toggle\"}\n").unwrap();
        assert_eq!(reply_of(&mut early), None);
        assert_eq!(listens.load(Ordering::SeqCst), 0);
        assert_eq!(toggles.load(Ordering::SeqCst), 0);
        // Switching on twice listens once.
        channel.set_listening(true).unwrap();
        channel.set_listening(true).unwrap();
        assert_eq!(listens.load(Ordering::SeqCst), 1);
        // The request that arrived early is served now, not lost silently.
        assert_eq!(reply_of(&mut early).as_deref(), Some("{\"result\":\"started\"}\n"));
        // Switching off stops the thread (this joins it) and is repeatable.
        channel.set_listening(false).unwrap();
        channel.set_listening(false).unwrap();
        assert!(channel.running().is_none());
        // Switching on again listens again; here the fake has no listener left.
        assert!(channel.set_listening(true).is_err());
        assert_eq!(listens.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_queued_toggle_waits_for_the_editor_and_never_acts_once_abandoned() {
        let (sender, receiver) = async_channel::bounded(QUEUE_CAPACITY);
        let toggle = Arc::new(queued_toggle(sender));
        let stopping = Arc::new(AtomicBool::new(false));
        // The editor answers.
        let worker = {
            let (toggle, stopping) = (Arc::clone(&toggle), Arc::clone(&stopping));
            std::thread::spawn(move || toggle(&stopping))
        };
        let request = receiver.recv_blocking().unwrap();
        assert!(!request.is_abandoned());
        request.answer(Reply::Started);
        assert_eq!(worker.join().unwrap(), Reply::Started);
        // The channel is switched off while the editor has not answered.
        let worker = {
            let (toggle, stopping) = (Arc::clone(&toggle), Arc::clone(&stopping));
            std::thread::spawn(move || toggle(&stopping))
        };
        let request = receiver.recv_blocking().unwrap();
        stopping.store(true, Ordering::Release);
        assert_eq!(worker.join().unwrap(), Reply::Error);
        assert!(request.is_abandoned());
        // A full queue is an error at once.
        stopping.store(false, Ordering::Release);
        let held: Vec<_> = (0..QUEUE_CAPACITY)
            .map(|_| {
                let (reply, _) = mpsc::sync_channel(1);
                ToggleRequest { reply, abandoned: Arc::new(AtomicBool::new(false)) }
            })
            .collect();
        let (sender, _receiver) = async_channel::bounded(1);
        sender.try_send(held.into_iter().next().unwrap()).unwrap();
        assert_eq!(queued_toggle(sender)(&stopping), Reply::Error);
    }
}
