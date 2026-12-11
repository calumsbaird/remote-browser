//! How the client reaches the host. Today a WebSocket on the host's local port;
//! HP2P will be another implementation of [`Transport`].
use std::cell::RefCell;
use std::rc::Rc;

use rb_proto::{ToClient, ToHost};
use wasm_bindgen::prelude::*;
use web_sys::{BinaryType, MessageEvent, WebSocket};

pub trait Transport {
    fn send(&self, msg: &ToHost);
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LinkState {
    Connecting,
    Open,
    Closed,
}

/// A WebSocket that reconnects on its own.
pub struct WsTransport {
    url: String,
    ws: RefCell<Option<WebSocket>>,
    on_msg: Box<dyn Fn(ToClient)>,
    on_state: Box<dyn Fn(LinkState)>,
    retry_ms: RefCell<i32>,
}

impl WsTransport {
    pub fn connect(url: String, on_msg: impl Fn(ToClient) + 'static, on_state: impl Fn(LinkState) + 'static) -> Rc<Self> {
        let t = Rc::new(WsTransport {
            url,
            ws: RefCell::new(None),
            on_msg: Box::new(on_msg),
            on_state: Box::new(on_state),
            retry_ms: RefCell::new(500),
        });
        t.clone().open();
        t
    }

    fn open(self: Rc<Self>) {
        (self.on_state)(LinkState::Connecting);
        let ws = match WebSocket::new(&self.url) {
            Ok(ws) => ws,
            Err(_) => return self.retry(),
        };
        ws.set_binary_type(BinaryType::Arraybuffer);

        let me = self.clone();
        let onopen = Closure::<dyn FnMut()>::new(move || {
            *me.retry_ms.borrow_mut() = 500;
            (me.on_state)(LinkState::Open);
        });
        ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
        onopen.forget();

        let me = self.clone();
        let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
            if let Ok(buf) = e.data().dyn_into::<js_sys::ArrayBuffer>() {
                let bytes = js_sys::Uint8Array::new(&buf).to_vec();
                match rb_proto::decode::<ToClient>(&bytes) {
                    Ok(m) => (me.on_msg)(m),
                    Err(err) => web_sys::console::warn_1(&format!("bad message from host: {err}").into()),
                }
            }
        });
        ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
        onmessage.forget();

        let me = self.clone();
        let onclose = Closure::<dyn FnMut()>::new(move || {
            (me.on_state)(LinkState::Closed);
            me.clone().retry();
        });
        ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
        onclose.forget();

        *self.ws.borrow_mut() = Some(ws);
    }

    fn retry(self: Rc<Self>) {
        let ms = *self.retry_ms.borrow();
        *self.retry_ms.borrow_mut() = (ms * 2).min(8000);
        let me = self.clone();
        let f = Closure::once_into_js(move || me.open());
        let _ = web_sys::window().unwrap().set_timeout_with_callback_and_timeout_and_arguments_0(f.unchecked_ref(), ms);
    }
}

impl Transport for WsTransport {
    fn send(&self, msg: &ToHost) {
        if let Some(ws) = self.ws.borrow().as_ref() {
            if ws.ready_state() == WebSocket::OPEN {
                let _ = ws.send_with_u8_array(&rb_proto::encode(msg));
            }
        }
    }
}
