// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The HTTP server the self-test's BusyBox `wget` talks to, over QEMU's
//! user network (the guest reaches the host's 127.0.0.1 at 10.0.2.2):
//!
//! - `GET /hello`: a line of text;
//! - `GET /big`: [`BIG`] bytes of a pattern;
//! - `POST /check`: whether the body is that pattern, byte for byte
//!   (`same` or `different`): the guest sends back what it fetched;
//! - `GET /stream/N`: N MiB of the pattern, for `cargo xtask bench`;
//! - `PUT /sink`: takes the body and says how many bytes came and how
//!   many were missing (`copied left`), also for `cargo xtask bench`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

pub const HELLO: &str = "hello from the host\n";
/// The size of `/big`: many full frames, and more than a TCP window.
pub const BIG: usize = 1 << 20;

/// The `/big` pattern: no period short enough to hide a frame that went
/// to the wrong place. Printable bytes only: BusyBox's `wget
/// --post-file` measures the body with `strlen`, and a NUL would end it.
pub fn big() -> Vec<u8> {
    let mut state = 0x2545_f491u32;
    (0..BIG)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            b'!' + (state % 94) as u8
        })
        .collect()
}

/// Serve on a free port of 127.0.0.1, on threads of their own, until the
/// program ends. The port.
pub fn serve() -> std::io::Result<u16> {
    serve_on(0)
}

/// Serve on `port` of 127.0.0.1 (0: a free one), as [`serve`] does: for a
/// guest whose command line is fixed when it is built, and so its port.
pub fn serve_on(port: u16) -> std::io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let port = listener.local_addr()?.port();
    thread::spawn(move || {
        let big = std::sync::Arc::new(big());
        for stream in listener.incoming().flatten() {
            let big = big.clone();
            thread::spawn(move || {
                if let Err(error) = answer(stream, &big) {
                    println!("\nxtask: http: {error}");
                }
            });
        }
    });
    Ok(port)
}

/// `same`, or where `body` first differs from `big`, so that a failed
/// run says which bytes went wrong.
fn verdict(body: &[u8], big: &[u8]) -> String {
    if body == big {
        return "same\n".into();
    }
    let at = body
        .iter()
        .zip(big)
        .position(|(a, b)| a != b)
        .unwrap_or(body.len().min(big.len()));
    format!(
        "different: {} bytes, the first difference at {at}\n",
        body.len()
    )
}

fn answer(stream: TcpStream, big: &[u8]) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut words = request.split_whitespace();
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    if method == "GET"
        && let Some(mib) = path
            .strip_prefix("/stream/")
            .and_then(|n| n.parse::<usize>().ok())
    {
        let mut stream = stream;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
            mib * BIG
        )?;
        for _ in 0..mib {
            stream.write_all(big)?;
        }
        return stream.flush();
    }
    let (status, body): (&str, Vec<u8>) = match (method, path) {
        ("PUT", "/sink") => {
            // Taken in pieces: the body is as large as the sender likes.
            let mut left = length as u64;
            let copied = std::io::copy(&mut (&mut reader).take(left), &mut std::io::sink())?;
            left -= copied;
            ("200 OK", format!("{copied} {left}\n").into_bytes())
        }
        ("GET", "/hello") => ("200 OK", HELLO.into()),
        ("GET", "/big") => ("200 OK", big.to_vec()),
        ("POST", "/check") => {
            let mut body = vec![0; length];
            reader.read_exact(&mut body)?;
            ("200 OK", verdict(&body, big).into_bytes())
        }
        _ => ("404 Not Found", b"not found\n".to_vec()),
    };
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fetch(port: u16, request: &[u8]) -> Vec<u8> {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(request).unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        let end = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        answer.split_off(end + 4)
    }

    #[test]
    fn it_serves_and_checks_the_pattern() {
        let port = serve().unwrap();
        assert_eq!(
            fetch(port, b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n"),
            HELLO.as_bytes()
        );
        let big = fetch(port, b"GET /big HTTP/1.1\r\n\r\n");
        assert_eq!(big.len(), BIG);
        let mut post =
            format!("POST /check HTTP/1.1\r\nContent-Length: {BIG}\r\n\r\n").into_bytes();
        post.extend_from_slice(&big);
        assert_eq!(fetch(port, &post), b"same\n");
        let last = post.len() - 1;
        post[last] ^= 1;
        assert_eq!(
            fetch(port, &post),
            format!(
                "different: {BIG} bytes, the first difference at {}\n",
                BIG - 1
            )
            .as_bytes()
        );
        assert_eq!(
            fetch(port, b"GET /nothing HTTP/1.1\r\n\r\n"),
            b"not found\n"
        );
        let stream = fetch(port, b"GET /stream/3 HTTP/1.1\r\n\r\n");
        assert_eq!(stream.len(), 3 * BIG);
        assert!(stream.chunks(BIG).all(|chunk| chunk == big));
        let mut put = b"PUT /sink HTTP/1.1\r\nContent-Length: 300000\r\n\r\n".to_vec();
        put.resize(put.len() + 300_000, 0);
        assert_eq!(fetch(port, &put), b"300000 0\n");
    }
}
