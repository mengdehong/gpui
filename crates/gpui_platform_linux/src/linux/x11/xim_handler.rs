use std::{collections::VecDeque, default::Default};

use x11rb::protocol::{Event, xproto};
use xim::{AHashMap, AttributeName, Client, ClientError, ClientHandler, InputStyle};

const MAX_PENDING_REPEATS: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct KeyEventStamp {
    window: xproto::Window,
    keycode: xproto::Keycode,
    time: xproto::Timestamp,
}

impl From<&xproto::KeyPressEvent> for KeyEventStamp {
    fn from(event: &xproto::KeyPressEvent) -> Self {
        Self {
            window: event.event,
            keycode: event.detail,
            time: event.time,
        }
    }
}

pub enum XimCallbackEvent {
    XimXEvent { event: Event, is_held: bool },
    XimPreeditEvent(xproto::Window, String),
    XimCommitEvent(xproto::Window, String),
}

pub struct XimHandler {
    pub im_id: u16,
    pub ic_id: u16,
    pub connected: bool,
    pub window: xproto::Window,
    pub last_callback_event: Option<XimCallbackEvent>,
    pending_repeats: VecDeque<KeyEventStamp>,
}

impl XimHandler {
    pub fn new() -> Self {
        Self {
            im_id: Default::default(),
            ic_id: Default::default(),
            connected: false,
            window: Default::default(),
            last_callback_event: None,
            pending_repeats: VecDeque::new(),
        }
    }

    pub(super) fn record_forwarded_repeat(&mut self, event: &xproto::KeyPressEvent) {
        if self.pending_repeats.len() == MAX_PENDING_REPEATS {
            self.pending_repeats.pop_front();
        }
        self.pending_repeats.push_back(event.into());
    }

    fn take_forwarded_repeat(&mut self, event: &xproto::KeyPressEvent) -> bool {
        let stamp = event.into();
        self.pending_repeats
            .iter()
            .position(|pending| *pending == stamp)
            .and_then(|index| self.pending_repeats.remove(index))
            .is_some()
    }
}

impl<C: Client<XEvent = xproto::KeyPressEvent>> ClientHandler<C> for XimHandler {
    fn handle_connect(&mut self, client: &mut C) -> Result<(), ClientError> {
        client.open("C")
    }

    fn handle_open(&mut self, client: &mut C, input_method_id: u16) -> Result<(), ClientError> {
        self.im_id = input_method_id;

        client.get_im_values(input_method_id, &[AttributeName::QueryInputStyle])
    }

    fn handle_get_im_values(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        _attributes: AHashMap<AttributeName, Vec<u8>>,
    ) -> Result<(), ClientError> {
        let ic_attributes = client
            .build_ic_attributes()
            .push(AttributeName::InputStyle, InputStyle::PREEDIT_CALLBACKS)
            .push(AttributeName::ClientWindow, self.window)
            .push(AttributeName::FocusWindow, self.window)
            .build();
        client.create_ic(input_method_id, ic_attributes)
    }

    fn handle_create_ic(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.connected = true;
        self.ic_id = input_context_id;
        Ok(())
    }

    fn handle_commit(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
        text: &str,
    ) -> Result<(), ClientError> {
        self.last_callback_event = Some(XimCallbackEvent::XimCommitEvent(
            self.window,
            String::from(text),
        ));
        Ok(())
    }

    fn handle_forward_event(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
        _flag: xim::ForwardEventFlag,
        xev: C::XEvent,
    ) -> Result<(), ClientError> {
        match xev.response_type {
            x11rb::protocol::xproto::KEY_PRESS_EVENT => {
                self.last_callback_event = Some(XimCallbackEvent::XimXEvent {
                    is_held: self.take_forwarded_repeat(&xev),
                    event: Event::KeyPress(xev),
                });
            }
            x11rb::protocol::xproto::KEY_RELEASE_EVENT => {
                self.last_callback_event = Some(XimCallbackEvent::XimXEvent {
                    event: Event::KeyRelease(xev),
                    is_held: false,
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_close(&mut self, client: &mut C, _input_method_id: u16) -> Result<(), ClientError> {
        client.disconnect()
    }

    fn handle_preedit_draw(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
        _caret: i32,
        _chg_first: i32,
        _chg_len: i32,
        _status: xim::PreeditDrawStatus,
        preedit_string: &str,
        _feedbacks: Vec<xim::Feedback>,
    ) -> Result<(), ClientError> {
        // XIMReverse: 1, XIMPrimary: 8, XIMTertiary: 32: selected text
        // XIMUnderline: 2, XIMSecondary: 16: underlined text
        // XIMHighlight: 4: normal text
        // XIMVisibleToForward: 64, XIMVisibleToBackward: 128, XIMVisibleCenter: 256: text align position
        // XIMPrimary, XIMHighlight, XIMSecondary, XIMTertiary are not specified,
        // but interchangeable as above
        // Currently there's no way to support these.
        self.last_callback_event = Some(XimCallbackEvent::XimPreeditEvent(
            self.window,
            String::from(preedit_string),
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_repeats_match_their_original_press() {
        let first = xproto::KeyPressEvent {
            event: 1,
            detail: 33,
            time: 100,
            ..Default::default()
        };
        let second = xproto::KeyPressEvent { time: 101, ..first };
        let mut handler = XimHandler::new();
        handler.record_forwarded_repeat(&first);
        handler.record_forwarded_repeat(&second);

        assert!(!handler.take_forwarded_repeat(&xproto::KeyPressEvent { event: 2, ..first }));
        assert!(!handler.take_forwarded_repeat(&xproto::KeyPressEvent {
            detail: 34,
            ..first
        }));
        assert!(handler.take_forwarded_repeat(&second));
        assert!(handler.take_forwarded_repeat(&first));
        assert!(!handler.take_forwarded_repeat(&first));
    }

    #[test]
    fn repeats_consumed_by_xim_do_not_grow_the_queue() {
        let mut handler = XimHandler::new();
        for time in 0..=MAX_PENDING_REPEATS {
            handler.record_forwarded_repeat(&xproto::KeyPressEvent {
                time: time as xproto::Timestamp,
                ..Default::default()
            });
        }

        assert_eq!(handler.pending_repeats.len(), MAX_PENDING_REPEATS);
        assert!(!handler.take_forwarded_repeat(&xproto::KeyPressEvent::default()));
        assert!(handler.take_forwarded_repeat(&xproto::KeyPressEvent {
            time: 1,
            ..Default::default()
        }));
    }
}
