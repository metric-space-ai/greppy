//! RUSTSEC-2026-0724 and RUSTSEC-2026-0740: a message with a header field, a flag
//! or a type that `zbus` does not know must not end the connection to the
//! desktop's bus.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use zbus::blocking::{connection::Builder, MessageIterator};

/// A signal named `member`, with `flags` and, if there is one, a further field.
fn signal(member: &str, serial: u32, flags: u8, field: Option<u8>) -> Vec<u8> {
    let mut fields = Vec::new();
    let texts = [(1, b'o', "/a"), (2, b's', "a.b"), (3, b's', member)];
    let further = field.map(|code| (code, b's', "new"));
    for (code, kind, text) in texts.into_iter().chain(further) {
        fields.resize(fields.len().next_multiple_of(8), 0);
        fields.extend([code, 1, kind, 0]);
        fields.extend((text.len() as u32).to_le_bytes());
        fields.extend(text.as_bytes());
        fields.push(0);
    }
    let mut message = vec![b'l', 4, flags, 1, 0, 0, 0, 0];
    message.extend(serial.to_le_bytes());
    message.extend((fields.len() as u32).to_le_bytes());
    message.extend(fields);
    message.resize(message.len().next_multiple_of(8), 0);
    message
}

/// The other end of a connection between two programs, up to its first message.
fn accept(mut peer: UnixStream) -> UnixStream {
    let mut line = Vec::new();
    loop {
        let mut byte = [0];
        peer.read_exact(&mut byte).unwrap();
        line.push(byte[0]);
        if !line.ends_with(b"\r\n") {
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let answer = match text.trim_matches(['\0', '\r', '\n']) {
            "BEGIN" => return peer,
            "NEGOTIATE_UNIX_FD" => "ERROR\r\n",
            text if text.starts_with("AUTH") => "OK 0123456789abcdef0123456789abcdef\r\n",
            text => panic!("{text}"),
        };
        peer.write_all(answer.as_bytes()).unwrap();
        line.clear();
    }
}

/// The names of the signals that arrive when `messages` are sent.
fn received(messages: Vec<Vec<u8>>) -> Vec<String> {
    let (own, peer) = UnixStream::pair().unwrap();
    for end in [&own, &peer] {
        end.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    }
    let server = std::thread::spawn(move || accept(peer));
    let connection = Builder::async_io_unix_stream(own).p2p().build().unwrap();
    let arrived = MessageIterator::from(connection);
    let mut peer = server.join().unwrap();
    for message in messages {
        peer.write_all(&message).unwrap();
    }
    drop(peer);
    let name = |message: zbus::Message| message.header().member().unwrap().to_string();
    arrived.map_while(Result::ok).map(name).collect()
}

#[test]
fn an_unknown_field_or_flag_does_not_end_the_connection() {
    let names = received(vec![
        signal("Plain", 1, 0, None),
        signal("Field", 2, 0, Some(10)),
        signal("LastField", 3, 0, Some(255)),
        signal("Flag", 4, 0x88, None),
        signal("After", 5, 0, None),
    ]);
    assert_eq!(names, ["Plain", "Field", "LastField", "Flag", "After"]);
}

#[test]
fn a_message_of_an_unknown_type_does_not_end_the_connection() {
    let mut unknown = signal("Kind", 2, 0, None);
    unknown[1] = 9;
    let names = received(vec![
        signal("Plain", 1, 0, None),
        unknown,
        signal("After", 3, 0, None),
    ]);
    assert_eq!(names, ["Plain", "After"]);
}

#[test]
fn code_zero_stays_an_error() {
    let names = received(vec![
        signal("Plain", 1, 0, None),
        signal("Zero", 2, 0, Some(0)),
        signal("After", 3, 0, None),
    ]);
    assert_eq!(names, ["Plain"]);
}
