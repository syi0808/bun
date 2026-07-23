use std::cell::RefCell;
use std::collections::VecDeque;
use std::env;

use bun_core::ZigString;
use bun_jsc::{
    CallFrame, JSFunction, JSGlobalObject, JSType, JSUint8Array, JSValue, JsResult, Strong,
    ZigStringJsc, host_object::create_host_function_object,
};
use nwipc_error::ErrorCode;
use nwipc_peer::Peer;
use nwipc_peer_core::PortEvent;

const SESSION_ENV: &str = "NWIPC_SESSION_ID";
const GENERATION_ENV: &str = "NWIPC_GENERATION";
const PROTOCOL_ENV: &str = "NWIPC_PROTOCOL";
const MAXIMUM_POLL_EVENTS: usize = 256;

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

struct State {
    peer: Peer,
    handler: Option<Strong>,
    timer: Strong,
    pending: VecDeque<Vec<u8>>,
}

enum PumpEvent {
    Message(Vec<u8>),
    Writable,
    Close,
    Error(String),
}

pub fn install_if_configured(global: &JSGlobalObject) {
    if [SESSION_ENV, GENERATION_ENV, PROTOCOL_ENV]
        .iter()
        .any(|name| env::var_os(name).is_none())
    {
        return;
    }

    let binding = create_host_function_object(global, &[("connect", __jsc_host_connect, 0)]);
    global.to_js_value().put(global, b"__nwipc", binding);
}

#[bun_jsc::host_fn]
fn connect(global: &JSGlobalObject, _frame: &CallFrame) -> JsResult<JSValue> {
    if STATE.with(|state| state.borrow().is_some()) {
        return Err(global.throw_invalid_arguments(format_args!("NWIPC is already connected")));
    }

    let peer = Peer::initialize().map_err(|error| {
        global.throw_invalid_arguments(format_args!("Failed to initialize NWIPC: {error}"))
    })?;
    let port = create_host_function_object(
        global,
        &[
            ("send", __jsc_host_send, 1),
            ("close", __jsc_host_close, 0),
            ("setHandler", __jsc_host_set_handler, 1),
        ],
    );
    port.put(global, b"bufferedAmount", JSValue::from(0_u32));

    let poll = JSFunction::create(global, "poll", __jsc_host_poll, 0, Default::default());
    let set_interval = global
        .to_js_value()
        .get(global, b"setInterval")?
        .filter(|value| value.is_callable())
        .ok_or_else(|| {
            global.throw_invalid_arguments(format_args!("NWIPC requires setInterval"))
        })?;
    let timer = set_interval.call_with_global_this(global, &[poll, JSValue::from(1_u32)])?;
    STATE.with(|state| {
        *state.borrow_mut() = Some(State {
            peer,
            handler: None,
            timer: Strong::create(timer, global),
            pending: VecDeque::new(),
        });
    });

    Ok(port)
}

#[bun_jsc::host_fn]
fn send(global: &JSGlobalObject, frame: &CallFrame) -> JsResult<JSValue> {
    let value = frame.argument(0);
    let buffer = value.as_array_buffer(global).ok_or_else(|| {
        global.throw_invalid_arguments(format_args!("NWIPC send expects a Uint8Array"))
    })?;
    if buffer.typed_array_type != JSType::Uint8Array {
        return Err(global.throw_invalid_arguments(format_args!("NWIPC send expects a Uint8Array")));
    }
    let payload = buffer.byte_slice().to_vec();

    let result = STATE.with(|state| {
        let mut state = state.borrow_mut();
        let state = state.as_mut().ok_or("NWIPC port is closed".to_owned())?;
        if !state.pending.is_empty() {
            state.pending.push_back(payload);
            return Ok(false);
        }
        match state.peer.try_send(&payload) {
            Ok(()) => Ok(true),
            Err(error) if error.code() == ErrorCode::Backpressured => {
                state.pending.push_back(payload);
                Ok(false)
            }
            Err(error) => Err(error.to_string()),
        }
    });

    match result {
        Ok(true) => Ok(ZigString::static_str(b"sent").to_js(global)),
        Ok(false) => Ok(ZigString::static_str(b"backpressured").to_js(global)),
        Err(error) => Err(global.throw_invalid_arguments(format_args!("{error}"))),
    }
}

#[bun_jsc::host_fn]
fn set_handler(global: &JSGlobalObject, frame: &CallFrame) -> JsResult<JSValue> {
    let handler = frame.argument(0);
    if !handler.is_undefined() && !handler.is_object() {
        return Err(global.throw_invalid_arguments(format_args!(
            "NWIPC handler must be an object or undefined"
        )));
    }
    let updated = STATE.with(|state| {
        let mut state = state.borrow_mut();
        let Some(state) = state.as_mut() else {
            return false;
        };
        state.handler = (!handler.is_undefined()).then(|| Strong::create(handler, global));
        true
    });
    if !updated {
        return Err(global.throw_invalid_arguments(format_args!("NWIPC port is closed")));
    }
    Ok(JSValue::UNDEFINED)
}

#[bun_jsc::host_fn]
fn poll(global: &JSGlobalObject, _frame: &CallFrame) -> JsResult<JSValue> {
    let events = STATE.with(|state| {
        let mut state = state.borrow_mut();
        let Some(state) = state.as_mut() else {
            return Vec::new();
        };
        let mut events = Vec::new();

        if let Some(payload) = state.pending.front() {
            match state.peer.try_send(payload) {
                Ok(()) => {
                    state.pending.pop_front();
                    if state.pending.is_empty() {
                        events.push(PumpEvent::Writable);
                    }
                }
                Err(error) if error.code() == ErrorCode::Backpressured => {}
                Err(error) => events.push(PumpEvent::Error(error.to_string())),
            }
        }

        for _ in 0..MAXIMUM_POLL_EVENTS {
            match state.peer.try_receive() {
                Ok(Some(PortEvent::Message(payload))) => events.push(PumpEvent::Message(payload)),
                Ok(Some(PortEvent::Closed)) => {
                    events.push(PumpEvent::Close);
                    break;
                }
                Ok(None) => break,
                Err(error) => {
                    events.push(PumpEvent::Error(error.to_string()));
                    break;
                }
            }
        }
        events
    });

    let terminal = events
        .iter()
        .any(|event| matches!(event, PumpEvent::Close | PumpEvent::Error(_)));
    for event in events {
        dispatch(global, event)?;
    }
    if terminal {
        stop(global)?;
    }
    Ok(JSValue::UNDEFINED)
}

fn dispatch(global: &JSGlobalObject, event: PumpEvent) -> JsResult<()> {
    let handler = STATE.with(|state| {
        state
            .borrow()
            .as_ref()
            .and_then(|state| state.handler.as_ref())
            .map(Strong::get)
    });
    let Some(handler) = handler else {
        return Ok(());
    };

    let (name, argument) = match event {
        PumpEvent::Message(payload) => (
            b"message".as_slice(),
            Some(JSUint8Array::from_bytes_copy(global, &payload)),
        ),
        PumpEvent::Writable => (b"writable".as_slice(), None),
        PumpEvent::Close => (b"close".as_slice(), None),
        PumpEvent::Error(error) => (
            b"error".as_slice(),
            Some(ZigString::from_utf8(error.as_bytes()).to_js(global)),
        ),
    };
    if let Some(callback) = handler
        .get(global, name)?
        .filter(|value| value.is_callable())
    {
        let arguments = argument.as_slice();
        callback.call(global, handler, arguments)?;
    }
    Ok(())
}

#[bun_jsc::host_fn]
fn close(global: &JSGlobalObject, _frame: &CallFrame) -> JsResult<JSValue> {
    stop(global)?;
    Ok(JSValue::UNDEFINED)
}

fn stop(global: &JSGlobalObject) -> JsResult<()> {
    let state = STATE.with(|state| state.borrow_mut().take());
    if let Some(mut state) = state {
        let timer = state.timer.get();
        let _ = state.peer.close();
        if let Some(clear_interval) = global
            .to_js_value()
            .get(global, b"clearInterval")?
            .filter(|value| value.is_callable())
        {
            clear_interval.call_with_global_this(global, &[timer])?;
        }
    }
    Ok(())
}
