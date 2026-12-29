//! One upstream `ggrs` 0.10.2 `P2PSession` for one browser (TASK-016).
//!
//! This module has its own linear memory. The snapshotted game never sees it, so a rollback cannot
//! rewind the network state. It does no I/O: JavaScript hands it packets that came off the data
//! channel, takes the packets it wants to send, and carries out the requests it returns.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use ggrs::{
    Config, DesyncDetection, GameStateCell, GgrsError, GgrsEvent, GgrsRequest, InputStatus,
    Message, NonBlockingSocket, P2PSession, PlayerType, SessionBuilder, SessionState,
};
use sha2::{Digest, Sha256};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console)]
    fn error(text: &str);
}

struct Netplay;

impl Config for Netplay {
    type Input = u32;
    /// The game frame a cell was saved at. The state itself lives in the snapshot ring.
    type State = i32;
    type Address = usize;
}

#[derive(Default)]
struct Queues {
    incoming: Vec<Message>,
    outgoing: Vec<Vec<u8>>,
}

struct Socket {
    remote: usize,
    queues: Rc<RefCell<Queues>>,
}

impl NonBlockingSocket<usize> for Socket {
    fn send_to(&mut self, msg: &Message, _addr: &usize) {
        let bytes = bincode::serialize(msg).expect("a GGRS message serializes");
        self.queues.borrow_mut().outgoing.push(bytes);
    }

    fn receive_all_messages(&mut self) -> Vec<(usize, Message)> {
        let incoming = std::mem::take(&mut self.queues.borrow_mut().incoming);
        incoming.into_iter().map(|msg| (self.remote, msg)).collect()
    }
}

/// The most frames a player's own input may be held back.
const MAX_INPUT_DELAY: usize = 2;

/// Numbers per request in the array `advance` leaves in `requests`.
#[wasm_bindgen]
pub fn request_stride() -> usize {
    5
}

#[wasm_bindgen]
pub struct Endpoint {
    session: P2PSession<Netplay>,
    queues: Rc<RefCell<Queues>>,
    local: usize,
    cells: Vec<GameStateCell<i32>>,
    /// The cell of every frame GGRS can still ask about: (frame, saved game frame, cell).
    kept: VecDeque<(i32, i32, GameStateCell<i32>)>,
    max_prediction: usize,
    requests: Vec<i32>,
}

fn status(s: InputStatus) -> i32 {
    match s {
        InputStatus::Confirmed => 0,
        InputStatus::Predicted => 1,
        InputStatus::Disconnected => 2,
    }
}

#[wasm_bindgen]
impl Endpoint {
    /// `input_delay`: the input given to `advance` at frame i counts for frame i + input_delay, for
    /// both players. The first input_delay frames have the neutral input 0.
    #[wasm_bindgen(constructor)]
    pub fn new(
        local: usize,
        max_prediction: usize,
        input_delay: usize,
        fps: usize,
        disconnect_timeout_ms: u32,
        disconnect_notify_ms: u32,
        checksum_interval: u32,
    ) -> Result<Endpoint, JsError> {
        std::panic::set_hook(Box::new(|info| {
            error(&format!("GGRS module panicked: {info}"))
        }));
        if local > 1 {
            return Err(JsError::new("the local player is 0 or 1"));
        }
        if input_delay > MAX_INPUT_DELAY {
            return Err(JsError::new(&format!(
                "the input delay is 0 to {MAX_INPUT_DELAY} frames"
            )));
        }
        let remote = 1 - local;
        let queues = Rc::new(RefCell::new(Queues::default()));
        let socket = Socket {
            remote,
            queues: queues.clone(),
        };
        let player = |handle: usize| {
            if handle == local {
                PlayerType::Local
            } else {
                PlayerType::Remote(remote)
            }
        };
        let session = SessionBuilder::<Netplay>::new()
            .with_num_players(2)
            .with_max_prediction_window(max_prediction)?
            .with_input_delay(input_delay)
            .with_fps(fps)?
            .with_disconnect_timeout(Duration::from_millis(disconnect_timeout_ms.into()))
            .with_disconnect_notify_delay(Duration::from_millis(disconnect_notify_ms.into()))
            .with_desync_detection_mode(DesyncDetection::On {
                interval: checksum_interval,
            })
            .add_player(player(0), 0)?
            .add_player(player(1), 1)?
            .start_p2p_session(socket)?;
        Ok(Endpoint {
            session,
            queues,
            local,
            cells: Vec::new(),
            kept: VecDeque::new(),
            max_prediction,
            requests: Vec::new(),
        })
    }

    /// A packet that arrived on the data channel. Refuses bytes that are not a GGRS message.
    pub fn receive(&mut self, packet: &[u8]) -> Result<(), JsError> {
        let msg = bincode::deserialize(packet)
            .map_err(|e| JsError::new(&format!("not a GGRS packet: {e}")))?;
        self.queues.borrow_mut().incoming.push(msg);
        Ok(())
    }

    /// Handle received packets, time-outs and keep-alives. Never waits.
    pub fn poll(&mut self) {
        self.session.poll_remote_clients();
    }

    /// The next packet to send, if any.
    pub fn take_packet(&mut self) -> Option<Vec<u8>> {
        let mut queues = self.queues.borrow_mut();
        if queues.outgoing.is_empty() {
            None
        } else {
            Some(queues.outgoing.remove(0))
        }
    }

    /// Advance by one frame with the local input. Returns "" and leaves the requests to carry out
    /// in `requests`, or the name of the reason why GGRS does not advance now.
    pub fn advance(&mut self, input: u32) -> Result<String, JsError> {
        self.requests.clear();
        self.cells.clear();
        self.session.add_local_input(self.local, input)?;
        let requests = match self.session.advance_frame() {
            Ok(requests) => requests,
            Err(GgrsError::PredictionThreshold) => return Ok("PredictionThreshold".into()),
            Err(GgrsError::NotSynchronized) => return Ok("NotSynchronized".into()),
            Err(e) => return Err(e.into()),
        };
        for request in requests {
            let row = match request {
                GgrsRequest::SaveGameState { cell, frame } => {
                    self.cells.push(cell);
                    [0, frame, self.cells.len() as i32 - 1, 0, 0]
                }
                GgrsRequest::LoadGameState { cell, frame } => {
                    let saved = cell
                        .load()
                        .ok_or_else(|| JsError::new("GGRS asked to load an empty cell"))?;
                    [1, frame, saved, 0, 0]
                }
                GgrsRequest::AdvanceFrame { inputs } => {
                    let ((a, sa), (b, sb)) = (inputs[0], inputs[1]);
                    [2, a as i32, b as i32, status(sa), status(sb)]
                }
            };
            self.requests.extend(row);
        }
        Ok(String::new())
    }

    /// Rows of `request_stride` numbers: 0 save (frame, cell), 1 load (frame, saved game frame),
    /// 2 advance (input 0, input 1, status 0, status 1; status 0 confirmed, 1 predicted, 2 disconnected).
    pub fn requests(&self) -> Vec<i32> {
        self.requests.clone()
    }

    /// Answer to a save request: the state is in the ring as `game_frame`. It has no checksum yet.
    ///
    /// GGRS picks the checksum it sends to the other side inside `advance_frame`, before the
    /// corrections it asks for in the same call have run. When the first inputs arrive several at a
    /// time, that is the checksum of a mispredicted state, and both sides report a desync that never
    /// happened. A cell without a checksum is not sent, so `confirm` adds it when the frame is final.
    pub fn saved(&mut self, cell: usize, frame: i32, game_frame: i32) {
        let cell = self.cells[cell].clone();
        cell.save(frame, Some(game_frame), None);
        self.kept.retain(|kept| kept.0 < frame);
        self.kept.push_back((frame, game_frame, cell));
        // GGRS has max_prediction cells and uses them in turn: older frames have lost theirs.
        while self.kept.len() > self.max_prediction {
            self.kept.pop_front();
        }
    }

    /// The state of `frame` can no longer change and has this checksum. Returns whether GGRS still
    /// has the frame.
    pub fn confirm(&mut self, frame: i32, checksum: u64) -> bool {
        let Some((_, game_frame, cell)) = self.kept.iter().find(|kept| kept.0 == frame) else {
            return false;
        };
        cell.save(frame, Some(*game_frame), Some(checksum.into()));
        true
    }

    /// Events since the last call, one JSON object per line.
    pub fn events(&mut self) -> String {
        let mut out = String::new();
        for event in self.session.events() {
            let line = match event {
                GgrsEvent::Synchronizing { total, count, .. } => {
                    format!(r#"{{"type":"Synchronizing","count":{count},"total":{total}}}"#)
                }
                GgrsEvent::Synchronized { .. } => r#"{"type":"Synchronized"}"#.into(),
                GgrsEvent::Disconnected { .. } => r#"{"type":"Disconnected"}"#.into(),
                GgrsEvent::NetworkInterrupted {
                    disconnect_timeout, ..
                } => {
                    format!(
                        r#"{{"type":"NetworkInterrupted","disconnectInMs":{disconnect_timeout}}}"#
                    )
                }
                GgrsEvent::NetworkResumed { .. } => r#"{"type":"NetworkResumed"}"#.into(),
                GgrsEvent::WaitRecommendation { skip_frames } => {
                    format!(r#"{{"type":"WaitRecommendation","skipFrames":{skip_frames}}}"#)
                }
                GgrsEvent::DesyncDetected {
                    frame,
                    local_checksum,
                    remote_checksum,
                    ..
                } => format!(
                    r#"{{"type":"DesyncDetected","frame":{frame},"local":"{local_checksum:016x}","remote":"{remote_checksum:016x}"}}"#
                ),
            };
            out.push_str(&line);
            out.push('\n');
        }
        out
    }

    pub fn running(&self) -> bool {
        self.session.current_state() == SessionState::Running
    }

    pub fn current_frame(&self) -> i32 {
        self.session.current_frame()
    }

    /// The last frame for which both inputs are known. With an input delay it can be ahead of the
    /// current frame.
    pub fn confirmed_frame(&self) -> i32 {
        self.session.confirmed_frame()
    }

    /// Inputs the other side has not acknowledged yet, or -1 while GGRS has no statistics.
    pub fn unacknowledged(&self) -> i32 {
        self.session
            .network_stats(1 - self.local)
            .map_or(-1, |s| s.send_queue_len as i32)
    }
}

/// SHA-256 fed piece by piece, so that hashing 820 MB needs no second copy of it.
#[wasm_bindgen]
#[derive(Default)]
pub struct Sha256Stream(Sha256);

#[wasm_bindgen]
impl Sha256Stream {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn hex(self) -> String {
        self.0
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}
