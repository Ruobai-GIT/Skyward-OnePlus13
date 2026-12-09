//! Blocking socket I/O against one absolute deadline, even when a peer
//! keeps sending a few bytes at a time.

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

pub(crate) fn remaining(until: Instant) -> io::Result<Duration> {
    until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())
        .ok_or_else(|| io::Error::new(ErrorKind::TimedOut, "the network operation's deadline expired"))
}

pub(crate) fn read(stream: &mut TcpStream, buf: &mut [u8], until: Instant) -> io::Result<usize> {
    loop {
        stream.set_read_timeout(Some(remaining(until)?))?;
        match stream.read(buf) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            got => return got,
        }
    }
}

pub(crate) fn read_exact(stream: &mut TcpStream, mut buf: &mut [u8], until: Instant) -> io::Result<()> {
    while !buf.is_empty() {
        let n = read(stream, buf, until)?;
        if n == 0 {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "the connection closed before the answer ended"));
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

pub(crate) fn write_all(stream: &mut TcpStream, mut buf: &[u8], until: Instant) -> io::Result<()> {
    while !buf.is_empty() {
        stream.set_write_timeout(Some(remaining(until)?))?;
        match stream.write(buf) {
            Ok(0) => return Err(io::Error::new(ErrorKind::WriteZero, "the connection stopped accepting the request")),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
