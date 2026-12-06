//! Story 5.2 matrix: responsive tokens, surface focus traversal, layered Esc, IME, static motion.

mod esc_ime;
mod focus;
mod render;
mod responsive;

use iced::event::Event;
use iced::keyboard::{self, Key, Location, Modifiers};
use mail_core::domain::{
    MessageBodyState, MessageId, StandardFolder, ThreadDetail, ThreadId, ThreadListRow,
    ThreadMessageDetail,
};

fn key_event(key: Key, shift: bool) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: Location::Standard,
        modifiers: if shift {
            Modifiers::SHIFT
        } else {
            Modifiers::empty()
        },
        text: None,
        repeat: false,
    })
}

fn sample_row(account_id: &mail_core::domain::AccountId) -> ThreadListRow {
    ThreadListRow {
        thread_id: ThreadId::new_v7(),
        account_id: account_id.clone(),
        account_display_name: String::from("Personal"),
        sender_name: String::from("Alice"),
        sender_address: String::from("alice@example.com"),
        subject: String::from("A long subject that must clip to one line"),
        snippet: String::from(
            "A very long snippet that would overflow the right triage lane if it ever wrapped",
        ),
        latest_message_at: String::from("2026-01-02T03:04:05Z"),
        latest_message_at_ms: 0,
        is_unread: true,
        is_starred: false,
        has_attachments: false,
        message_count: 1,
    }
}

fn sample_detail(account_id: &mail_core::domain::AccountId) -> ThreadDetail {
    let thread_id = ThreadId::new_v7();
    ThreadDetail {
        thread_id,
        account_id: account_id.clone(),
        account_display_name: String::from("Personal"),
        subject: String::from("Hello"),
        is_unread: false,
        is_starred: false,
        messages: vec![ThreadMessageDetail {
            message_id: MessageId::new_v7(),
            account_id: account_id.clone(),
            standard_folder: StandardFolder::Inbox,
            from_name: String::from("Alice"),
            from_address: String::from("alice@example.com"),
            to_addresses: vec![String::from("me@example.com")],
            cc_addresses: Vec::new(),
            subject: String::from("Hello"),
            snippet: String::from("Hi"),
            received_at: String::from("2026-01-02T03:04:05Z"),
            received_at_ms: 0,
            is_unread: false,
            is_starred: false,
            has_attachments: false,
            body_state: MessageBodyState::Cached,
            body_plain: String::from("Hi"),
            raw_plain: None,
            raw_html: None,
            attachments: Vec::new(),
        }],
    }
}
