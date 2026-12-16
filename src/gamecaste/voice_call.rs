use crate::ipc::Data;
use base::message_proto::{Message, MessageBox};
use hbb_common::{
    log,
    protobuf::Message as _,
    tokio::{
        self,
        sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
        time::{sleep, Duration},
    },
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Instant,
};

const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
// A peer sets the pace of requests.
const LOG_INTERVAL: Duration = Duration::from_secs(10);
// No shell is listening (the technician mode, say) or another admin is talking.
const CANNOT_CALL: &str = "На этом ПК сейчас нельзя позвонить";
const NO_MICROPHONE: &str = "Игрок ответил, но на этом ПК не найден микрофон";

struct Call {
    id: u64,
    conn_id: i32,
    admin: String,
    requested_at: Instant,
    to_conn: UnboundedSender<Data>,
    // The answer handed to the connection; None while the player is asked.
    answer: Option<bool>,
    active: bool,
    // The device the audio service captures, for the shell to show.
    mic: Option<String>,
    // Why this side ended the call, reported once the connection has ended it.
    end_reason: Option<&'static str>,
}

// Lock order: CALL, then SUBSCRIBERS.
static CALL: Mutex<Option<Call>> = Mutex::new(None);
static SUBSCRIBERS: Mutex<Vec<UnboundedSender<Value>>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A peer asks for a voice call. The club host shows the player no connection
/// manager window, so the GameCaste shell asks the player instead; with no shell
/// listening, or while another peer's call is on, the request is refused at once.
pub fn on_request(conn_id: i32, admin: &str, to_conn: &UnboundedSender<Data>) {
    if crate::common::gamecaste_is_admin_edition() {
        return;
    }
    let mut call = CALL.lock().unwrap();
    if let Some(current) = call.as_ref() {
        if current.conn_id != conn_id {
            hbb_common::throttled_log!(
                LOG_INTERVAL,
                info,
                "Voice call from #{} refused: a call with #{} is on",
                conn_id,
                current.conn_id
            );
            to_conn.send(Data::VoiceCallResponse(false)).ok();
            notify_admin(to_conn, CANNOT_CALL);
        }
        return;
    }
    if !has_subscribers() {
        hbb_common::throttled_log!(
            LOG_INTERVAL,
            info,
            "Voice call from #{} refused: the shell is not listening",
            conn_id
        );
        to_conn.send(Data::VoiceCallResponse(false)).ok();
        notify_admin(to_conn, CANNOT_CALL);
        return;
    }
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let request = Call {
        id,
        conn_id,
        // The peer names itself; the shell reads lines of a bounded length.
        admin: admin.chars().take(64).collect(),
        requested_at: Instant::now(),
        to_conn: to_conn.clone(),
        answer: None,
        active: false,
        mic: None,
        end_reason: None,
    };
    broadcast(request_event(&request));
    *call = Some(request);
    drop(call);
    hbb_common::throttled_log!(
        LOG_INTERVAL,
        info,
        "Voice call {} from #{} is put to the player",
        id,
        conn_id
    );
    tokio::spawn(async move {
        sleep(ANSWER_TIMEOUT).await;
        expire(id);
    });
}

/// The connection answered the request, as told from here or by its connection
/// manager.
pub fn on_answer(conn_id: i32, accepted: bool) {
    // The club host's audio service opens the default input device.
    let mic = if accepted {
        crate::get_default_sound_input()
    } else {
        None
    };
    let mut call = CALL.lock().unwrap();
    if call.as_ref().map_or(true, |c| c.conn_id != conn_id) {
        return;
    }
    if !accepted {
        finish(&mut call, "declined");
        return;
    }
    if let Some(current) = call.as_mut() {
        current.answer = Some(true);
        current.active = true;
        current.mic = mic;
        // Whatever this side asked for before, the call is on now and the player
        // must be able to end it.
        current.end_reason = None;
        log::info!(
            "Voice call {} with #{} started on {:?}",
            current.id,
            conn_id,
            current.mic
        );
        broadcast(started_event(current));
    }
}

/// The connection's call is over: the peer hung up or withdrew the request, or the
/// connection closed.
pub fn on_ended(conn_id: i32, reason: &'static str) {
    let mut call = CALL.lock().unwrap();
    if call.as_ref().map_or(false, |c| c.conn_id == conn_id) {
        finish(&mut call, reason);
    }
}

/// While the player is asked, no admin's mouse or keyboard reaches the PC, so the
/// answer is the player's own.
pub fn blocks_input() -> bool {
    CALL.lock()
        .unwrap()
        .as_ref()
        .map_or(false, |c| c.answer.is_none())
}

/// The player's answer, from the shell. False if no such request is waiting.
pub fn answer(id: u64, accept: bool) -> bool {
    let no_microphone = accept && crate::get_default_sound_input().is_none();
    let mut call = CALL.lock().unwrap();
    let Some(current) = call.as_mut().filter(|c| c.id == id && c.answer.is_none()) else {
        return false;
    };
    let accept = accept && !no_microphone;
    current.answer = Some(accept);
    if no_microphone {
        current.end_reason = Some("no_microphone");
    } else if !accept {
        current.end_reason = Some("declined");
    }
    let to_conn = current.to_conn.clone();
    tell(&mut call, Data::VoiceCallResponse(accept));
    if no_microphone {
        notify_admin(&to_conn, NO_MICROPHONE);
    }
    true
}

/// The player ends the call, or turns the request down, from the shell. False if
/// there is no such call.
pub fn end(id: u64) -> bool {
    let mut call = CALL.lock().unwrap();
    let Some(current) = call.as_mut().filter(|c| c.id == id) else {
        return false;
    };
    if current.end_reason.is_some() {
        return true;
    }
    let data = if current.answer.is_none() {
        current.answer = Some(false);
        current.end_reason = Some("declined");
        Data::VoiceCallResponse(false)
    } else {
        current.end_reason = Some("ended_by_player");
        Data::CloseVoiceCall(String::new())
    };
    tell(&mut call, data);
    true
}

/// Events for one shell connection, starting with the request waiting or the call
/// on now.
pub fn subscribe() -> UnboundedReceiver<Value> {
    let (tx, rx) = unbounded_channel();
    let call = CALL.lock().unwrap();
    if let Some(current) = call.as_ref() {
        if current.active {
            tx.send(started_event(current)).ok();
        } else if current.answer.is_none() {
            tx.send(request_event(current)).ok();
        }
    }
    SUBSCRIBERS.lock().unwrap().push(tx);
    rx
}

/// A subscribed shell connection is gone. With no shell left to show the request
/// or the call, it ends: the microphone is never on without the player seeing it.
pub fn unsubscribed() {
    let mut call = CALL.lock().unwrap();
    if has_subscribers() {
        return;
    }
    let Some(current) = call.as_mut().filter(|c| c.end_reason.is_none()) else {
        return;
    };
    current.end_reason = Some("no_ui");
    let data = if current.answer.is_none() {
        current.answer = Some(false);
        Data::VoiceCallResponse(false)
    } else {
        Data::CloseVoiceCall(String::new())
    };
    tell(&mut call, data);
}

fn expire(id: u64) {
    let mut call = CALL.lock().unwrap();
    let Some(current) = call.as_mut().filter(|c| c.id == id && c.answer.is_none()) else {
        return;
    };
    current.answer = Some(false);
    current.end_reason = Some("timeout");
    tell(&mut call, Data::VoiceCallResponse(false));
}

// The connection acts on it and then calls on_answer or on_ended; a connection
// that is gone cannot, so the call ends here.
fn tell(call: &mut Option<Call>, data: Data) {
    if call
        .as_ref()
        .map_or(false, |c| c.to_conn.send(data).is_err())
    {
        finish(call, "disconnected");
    }
}

fn finish(call: &mut Option<Call>, reason: &'static str) {
    let Some(ended) = call.take() else {
        return;
    };
    let reason = ended.end_reason.unwrap_or(reason);
    hbb_common::throttled_log!(
        LOG_INTERVAL,
        info,
        "Voice call {} with #{} ended: {}",
        ended.id,
        ended.conn_id,
        reason
    );
    broadcast(json!({
        "type": "event",
        "event": "voice_call_ended",
        "call": ended.id,
        "reason": reason,
    }));
}

fn request_event(call: &Call) -> Value {
    json!({
        "type": "event",
        "event": "voice_call_request",
        "call": call.id,
        "admin": call.admin,
        "timeout": ANSWER_TIMEOUT.saturating_sub(call.requested_at.elapsed()).as_secs(),
    })
}

// Shown to the admin as is: their client has no translation for it, and the
// clubs are Russian-speaking.
fn notify_admin(to_conn: &UnboundedSender<Data>, text: &str) {
    let mut msg = Message::new();
    msg.set_message_box(MessageBox {
        msgtype: "custom-nook-nocancel-hasclose".to_owned(),
        title: "Voice call".to_owned(),
        text: text.to_owned(),
        ..Default::default()
    });
    match msg.write_to_bytes() {
        Ok(bytes) => {
            to_conn.send(Data::RawMessage(bytes)).ok();
        }
        Err(err) => log::error!("Failed to encode the voice call notice: {}", err),
    }
}

fn started_event(call: &Call) -> Value {
    let mut event = json!({"type": "event", "event": "voice_call_started", "call": call.id});
    if let Some(mic) = &call.mic {
        event["mic"] = mic.as_str().into();
    }
    event
}

fn broadcast(event: Value) {
    SUBSCRIBERS
        .lock()
        .unwrap()
        .retain(|tx| tx.send(event.clone()).is_ok());
}

fn has_subscribers() -> bool {
    let mut subscribers = SUBSCRIBERS.lock().unwrap();
    subscribers.retain(|tx| !tx.is_closed());
    !subscribers.is_empty()
}
