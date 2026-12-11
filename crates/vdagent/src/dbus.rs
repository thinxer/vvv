//! Minimal pure-Rust D-Bus 1.0 `AF_UNIX` wire client with `SCM_RIGHTS` FD passing.
use std::{
    collections::{BTreeMap, VecDeque},
    env, io, mem,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    ptr,
};

pub const MSG_METHOD_CALL: u8 = 1;
pub const MSG_METHOD_RETURN: u8 = 2;
pub const MSG_ERROR: u8 = 3;
pub const MSG_SIGNAL: u8 = 4;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SENDER: u8 = 7;
const FIELD_SIGNATURE: u8 = 8;
const FIELD_UNIX_FDS: u8 = 9;

const MAX_DBUS_MESSAGE_LEN: usize = 32 * 1024 * 1024;
const MAX_ATTACHED_FDS: usize = 16;

#[derive(Debug)]
pub enum DbusValue {
    Byte(u8),
    Bool(bool),
    Int16(i16),
    Uint16(u16),
    Int32(i32),
    Uint32(u32),
    Int64(i64),
    Uint64(u64),
    Double(f64),
    String(String),
    ObjectPath(String),
    Signature(String),
    UnixFd(u32),
    Variant(String, Box<DbusValue>),
    Array(String, Vec<DbusValue>),
    Struct(Vec<DbusValue>),
    Dict(BTreeMap<String, DbusValue>),
}

impl DbusValue {
    pub fn variant_str(s: impl Into<String>) -> Self {
        Self::Variant("s".into(), Box::new(Self::String(s.into())))
    }

    pub fn variant_u32(v: u32) -> Self {
        Self::Variant("u".into(), Box::new(Self::Uint32(v)))
    }

    #[cfg(test)]
    pub fn variant_bool(v: bool) -> Self {
        Self::Variant("b".into(), Box::new(Self::Bool(v)))
    }

    pub fn variant_string_array(items: Vec<String>) -> Self {
        Self::Variant(
            "as".into(),
            Box::new(Self::Array(
                "s".into(),
                items.into_iter().map(Self::String).collect(),
            )),
        )
    }

    pub fn unwrap_variant(&self) -> &Self {
        match self {
            Self::Variant(_, inner) => inner.unwrap_variant(),
            other => other,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self.unwrap_variant() {
            Self::String(s) | Self::ObjectPath(s) | Self::Signature(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self.unwrap_variant() {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        match self.unwrap_variant() {
            Self::Uint32(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_string_vec(&self) -> Option<Vec<String>> {
        match self.unwrap_variant() {
            Self::Array(_, items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(item.as_str()?.to_owned());
                }
                Some(out)
            }
            _ => None,
        }
    }

    pub fn as_vardict(&self) -> Option<&BTreeMap<String, DbusValue>> {
        match self.unwrap_variant() {
            Self::Dict(map) => Some(map),
            _ => None,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug)]
pub struct DbusMessage {
    pub msg_type: u8,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub signature: String,
    pub body: Vec<DbusValue>,
    pub fds: Vec<OwnedFd>,
}

#[inline]
fn align_up(pos: usize, align: usize) -> usize {
    (pos + (align - 1)) & !(align - 1)
}

fn pad_to(buf: &mut Vec<u8>, align: usize) {
    let target = align_up(buf.len(), align);
    if target > buf.len() {
        buf.resize(target, 0);
    }
}

/// Return `(element_alignment, next_index)` for one complete D-Bus type starting at `sig[idx..]`.
pub fn next_single_type(sig: &str, idx: usize) -> io::Result<(usize, usize)> {
    let bytes = sig.as_bytes();
    let Some(&b) = bytes.get(idx) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated D-Bus signature",
        ));
    };
    match b {
        b'y' | b'g' | b'v' => Ok((1, idx + 1)),
        b'n' | b'q' => Ok((2, idx + 1)),
        b'b' | b'i' | b'u' | b's' | b'o' | b'h' => Ok((4, idx + 1)),
        b'x' | b't' | b'd' => Ok((8, idx + 1)),
        b'a' => {
            let (_, end) = next_single_type(sig, idx + 1)?;
            Ok((4, end))
        }
        b'(' => {
            let mut cur = idx + 1;
            if bytes.get(cur) == Some(&b')') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty D-Bus struct signature",
                ));
            }
            while bytes.get(cur) != Some(&b')') {
                let (_, next) = next_single_type(sig, cur)?;
                cur = next;
            }
            Ok((8, cur + 1))
        }
        b'{' => {
            let (_, k_end) = next_single_type(sig, idx + 1)?;
            let (_, v_end) = next_single_type(sig, k_end)?;
            if bytes.get(v_end) != Some(&b'}') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed D-Bus dict entry signature",
                ));
            }
            Ok((8, v_end + 1))
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported D-Bus signature byte {other:#x}"),
        )),
    }
}

pub struct BodyEncoder {
    buf: Vec<u8>,
}

impl BodyEncoder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn write_value(&mut self, val: &DbusValue) -> io::Result<()> {
        match val {
            DbusValue::Byte(v) => self.buf.push(*v),
            DbusValue::Bool(v) => {
                pad_to(&mut self.buf, 4);
                self.buf.extend_from_slice(&u32::from(*v).to_le_bytes());
            }
            DbusValue::Int16(v) => {
                pad_to(&mut self.buf, 2);
                self.buf.extend_from_slice(&v.to_le_bytes());
            }
            DbusValue::Uint16(v) => {
                pad_to(&mut self.buf, 2);
                self.buf.extend_from_slice(&v.to_le_bytes());
            }
            DbusValue::Int32(v) => {
                pad_to(&mut self.buf, 4);
                self.buf.extend_from_slice(&v.to_le_bytes());
            }
            DbusValue::Uint32(v) | DbusValue::UnixFd(v) => {
                pad_to(&mut self.buf, 4);
                self.buf.extend_from_slice(&v.to_le_bytes());
            }
            DbusValue::Int64(v) => {
                pad_to(&mut self.buf, 8);
                self.buf.extend_from_slice(&v.to_le_bytes());
            }
            DbusValue::Uint64(v) => {
                pad_to(&mut self.buf, 8);
                self.buf.extend_from_slice(&v.to_le_bytes());
            }
            DbusValue::Double(v) => {
                pad_to(&mut self.buf, 8);
                self.buf.extend_from_slice(&v.to_le_bytes());
            }
            DbusValue::String(s) | DbusValue::ObjectPath(s) => {
                pad_to(&mut self.buf, 4);
                self.buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
                self.buf.extend_from_slice(s.as_bytes());
                self.buf.push(0);
            }
            DbusValue::Signature(s) => {
                if s.len() > 255 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "D-Bus signature > 255 bytes",
                    ));
                }
                self.buf.push(s.len() as u8);
                self.buf.extend_from_slice(s.as_bytes());
                self.buf.push(0);
            }
            DbusValue::Variant(sig, inner) => {
                self.write_value(&DbusValue::Signature(sig.clone()))?;
                self.write_value(inner)?;
            }
            DbusValue::Array(elem_sig, items) => {
                let (elem_align, _) = next_single_type(elem_sig, 0)?;
                pad_to(&mut self.buf, 4);
                let len_pos = self.buf.len();
                self.buf.extend_from_slice(&0u32.to_le_bytes());
                // D-Bus spec: pad to element alignment even when array is empty.
                pad_to(&mut self.buf, elem_align);
                let elems_start = self.buf.len();
                for item in items {
                    self.write_value(item)?;
                }
                let byte_len = (self.buf.len() - elems_start) as u32;
                self.buf[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());
            }
            DbusValue::Struct(fields) => {
                pad_to(&mut self.buf, 8);
                for f in fields {
                    self.write_value(f)?;
                }
            }
            DbusValue::Dict(map) => {
                pad_to(&mut self.buf, 4);
                let len_pos = self.buf.len();
                self.buf.extend_from_slice(&0u32.to_le_bytes());
                pad_to(&mut self.buf, 8);
                let elems_start = self.buf.len();
                for (k, v) in map {
                    pad_to(&mut self.buf, 8);
                    self.write_value(&DbusValue::String(k.clone()))?;
                    self.write_value(v)?;
                }
                let byte_len = (self.buf.len() - elems_start) as u32;
                self.buf[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());
            }
        }
        Ok(())
    }
}

pub fn encode_method_call(
    serial: u32,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    signature: &str,
    args: &[DbusValue],
) -> io::Result<Vec<u8>> {
    let mut body_enc = BodyEncoder::new();
    for arg in args {
        body_enc.write_value(arg)?;
    }
    let body = body_enc.into_bytes();

    let mut msg = Vec::with_capacity(128 + body.len());
    msg.push(b'l');
    msg.push(MSG_METHOD_CALL);
    msg.push(0);
    msg.push(1);
    msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
    msg.extend_from_slice(&serial.to_le_bytes());

    let fields_len_pos = msg.len();
    msg.extend_from_slice(&0u32.to_le_bytes()); // offset 12..16; 16 is already 8-byte aligned.
    let fields_start = msg.len();

    let mut push_field = |code: u8, sig: &str, val: DbusValue| -> io::Result<()> {
        pad_to(&mut msg, 8);
        msg.push(code);
        msg.push(sig.len() as u8);
        msg.extend_from_slice(sig.as_bytes());
        msg.push(0);
        match val {
            DbusValue::String(s) | DbusValue::ObjectPath(s) => {
                pad_to(&mut msg, 4);
                msg.extend_from_slice(&(s.len() as u32).to_le_bytes());
                msg.extend_from_slice(s.as_bytes());
                msg.push(0);
            }
            DbusValue::Signature(s) => {
                msg.push(s.len() as u8);
                msg.extend_from_slice(s.as_bytes());
                msg.push(0);
            }
            DbusValue::Uint32(u) => {
                pad_to(&mut msg, 4);
                msg.extend_from_slice(&u.to_le_bytes());
            }
            _ => unreachable!(),
        }
        Ok(())
    };

    push_field(FIELD_PATH, "o", DbusValue::ObjectPath(path.into()))?;
    push_field(FIELD_INTERFACE, "s", DbusValue::String(interface.into()))?;
    push_field(FIELD_MEMBER, "s", DbusValue::String(member.into()))?;
    push_field(
        FIELD_DESTINATION,
        "s",
        DbusValue::String(destination.into()),
    )?;
    if !signature.is_empty() {
        push_field(FIELD_SIGNATURE, "g", DbusValue::Signature(signature.into()))?;
    }

    let fields_len = (msg.len() - fields_start) as u32;
    msg[fields_len_pos..fields_len_pos + 4].copy_from_slice(&fields_len.to_le_bytes());
    pad_to(&mut msg, 8);
    msg.extend_from_slice(&body);
    Ok(msg)
}

struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
    big_endian: bool,
}

impl<'a> Decoder<'a> {
    fn new(buf: &'a [u8], pos: usize, big_endian: bool) -> Self {
        Self {
            buf,
            pos,
            big_endian,
        }
    }

    fn align(&mut self, align: usize) -> io::Result<()> {
        let next = align_up(self.pos, align);
        if next > self.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "D-Bus alignment overrun",
            ));
        }
        self.pos = next;
        Ok(())
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.buf.len())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "D-Bus value overrun")
            })?;
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_u16(&mut self) -> io::Result<u16> {
        self.align(2)?;
        let b = self.take(2)?;
        Ok(if self.big_endian {
            u16::from_be_bytes([b[0], b[1]])
        } else {
            u16::from_le_bytes([b[0], b[1]])
        })
    }

    fn read_i16(&mut self) -> io::Result<i16> {
        Ok(self.read_u16()? as i16)
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        self.align(4)?;
        let b = self.take(4)?;
        Ok(if self.big_endian {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        })
    }

    fn read_i32(&mut self) -> io::Result<i32> {
        Ok(self.read_u32()? as i32)
    }

    fn read_u64(&mut self) -> io::Result<u64> {
        self.align(8)?;
        let b = self.take(8)?;
        let arr: [u8; 8] = b.try_into().unwrap();
        Ok(if self.big_endian {
            u64::from_be_bytes(arr)
        } else {
            u64::from_le_bytes(arr)
        })
    }

    fn read_i64(&mut self) -> io::Result<i64> {
        Ok(self.read_u64()? as i64)
    }

    fn read_string(&mut self) -> io::Result<String> {
        let len = self.read_u32()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        if nul != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing D-Bus string NUL terminator",
            ));
        }
        String::from_utf8(bytes.to_vec())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn read_signature(&mut self) -> io::Result<String> {
        let len = self.read_u8()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        if nul != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing D-Bus signature NUL terminator",
            ));
        }
        String::from_utf8(bytes.to_vec())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn read_value(&mut self, sig: &str) -> io::Result<DbusValue> {
        let bytes = sig.as_bytes();
        let Some(&b) = bytes.first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty single-value signature",
            ));
        };
        match b {
            b'y' => Ok(DbusValue::Byte(self.read_u8()?)),
            b'b' => Ok(DbusValue::Bool(self.read_u32()? != 0)),
            b'n' => Ok(DbusValue::Int16(self.read_i16()?)),
            b'q' => Ok(DbusValue::Uint16(self.read_u16()?)),
            b'i' => Ok(DbusValue::Int32(self.read_i32()?)),
            b'u' => Ok(DbusValue::Uint32(self.read_u32()?)),
            b'x' => Ok(DbusValue::Int64(self.read_i64()?)),
            b't' => Ok(DbusValue::Uint64(self.read_u64()?)),
            b'd' => Ok(DbusValue::Double(f64::from_bits(self.read_u64()?))),
            b's' => Ok(DbusValue::String(self.read_string()?)),
            b'o' => Ok(DbusValue::ObjectPath(self.read_string()?)),
            b'g' => Ok(DbusValue::Signature(self.read_signature()?)),
            b'h' => Ok(DbusValue::UnixFd(self.read_u32()?)),
            b'v' => {
                let inner_sig = self.read_signature()?;
                let (_, end) = next_single_type(&inner_sig, 0)?;
                if end != inner_sig.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "variant signature has multiple types",
                    ));
                }
                let inner = self.read_value(&inner_sig)?;
                Ok(DbusValue::Variant(inner_sig, Box::new(inner)))
            }
            b'a' => {
                let elem_sig = &sig[1..];
                let (elem_align, _) = next_single_type(elem_sig, 0)?;
                let byte_len = self.read_u32()? as usize;
                self.align(elem_align)?;
                let end_pos = self
                    .pos
                    .checked_add(byte_len)
                    .filter(|&e| e <= self.buf.len())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::UnexpectedEof, "D-Bus array overrun")
                    })?;

                if elem_sig == "{sv}" {
                    let mut dict = BTreeMap::new();
                    while self.pos < end_pos {
                        self.align(8)?;
                        let k = self.read_string()?;
                        let v = self.read_value("v")?;
                        dict.insert(k, v);
                    }
                    if self.pos != end_pos {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "D-Bus vardict element boundary mismatch",
                        ));
                    }
                    return Ok(DbusValue::Dict(dict));
                }

                let mut items = Vec::new();
                while self.pos < end_pos {
                    items.push(self.read_value(elem_sig)?);
                }
                if self.pos != end_pos {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "D-Bus array element boundary mismatch",
                    ));
                }
                Ok(DbusValue::Array(elem_sig.to_owned(), items))
            }
            b'(' => {
                self.align(8)?;
                let inner = &sig[1..sig.len() - 1];
                let values = self.read_sequence(inner)?;
                Ok(DbusValue::Struct(values))
            }
            b'{' => {
                self.align(8)?;
                let inner = &sig[1..sig.len() - 1];
                let values = self.read_sequence(inner)?;
                Ok(DbusValue::Struct(values))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported D-Bus signature {sig:?}"),
            )),
        }
    }

    fn read_sequence(&mut self, sig: &str) -> io::Result<Vec<DbusValue>> {
        let mut out = Vec::new();
        let mut idx = 0;
        while idx < sig.len() {
            let (_, next) = next_single_type(sig, idx)?;
            out.push(self.read_value(&sig[idx..next])?);
            idx = next;
        }
        Ok(out)
    }
}

/// Inspect buffer for a complete D-Bus message; returns `Ok(Some((total_bytes, unix_fds_count)))`.
fn peek_frame_size(buf: &[u8]) -> io::Result<Option<(usize, usize)>> {
    if buf.len() < 16 {
        return Ok(None);
    }
    let big_endian = match buf[0] {
        b'l' => false,
        b'B' => true,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad D-Bus endian flag {other:#x}"),
            ));
        }
    };
    if buf[3] != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported D-Bus version {}", buf[3]),
        ));
    }
    let read_u32 = |s: &[u8]| {
        if big_endian {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        }
    };
    let body_len = read_u32(&buf[4..8]) as usize;
    let fields_len = read_u32(&buf[12..16]) as usize;
    if body_len > MAX_DBUS_MESSAGE_LEN || fields_len > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "D-Bus message exceeds size limit",
        ));
    }
    let header_padded = align_up(16 + fields_len, 8);
    let total = header_padded + body_len;
    if buf.len() < total {
        return Ok(None);
    }

    // Scan header fields for FIELD_UNIX_FDS (9).
    let mut dec = Decoder::new(&buf[..16 + fields_len], 16, big_endian);
    let mut unix_fds = 0usize;
    while dec.pos < 16 + fields_len {
        dec.align(8)?;
        let code = dec.read_u8()?;
        let val = dec.read_value("v")?;
        if code == FIELD_UNIX_FDS
            && let Some(n) = val.as_u32()
        {
            unix_fds = n as usize;
        }
    }
    Ok(Some((total, unix_fds)))
}

pub fn decode_message(frame: &[u8], fds: Vec<OwnedFd>) -> io::Result<DbusMessage> {
    let big_endian = frame[0] == b'B';
    let msg_type = frame[1];
    let flags = frame[2];
    let mut dec = Decoder::new(frame, 4, big_endian);
    let body_len = dec.read_u32()? as usize;
    let serial = dec.read_u32()?;
    let fields_len = dec.read_u32()? as usize;

    let fields_end = 16 + fields_len;
    let mut path = None;
    let mut interface = None;
    let mut member = None;
    let mut error_name = None;
    let mut reply_serial = None;
    let mut destination = None;
    let mut sender = None;
    let mut signature = String::new();

    let mut hdec = Decoder::new(&frame[..fields_end], 16, big_endian);
    while hdec.pos < fields_end {
        hdec.align(8)?;
        let code = hdec.read_u8()?;
        let val = hdec.read_value("v")?;
        match code {
            FIELD_PATH => path = val.as_str().map(str::to_owned),
            FIELD_INTERFACE => interface = val.as_str().map(str::to_owned),
            FIELD_MEMBER => member = val.as_str().map(str::to_owned),
            FIELD_ERROR_NAME => error_name = val.as_str().map(str::to_owned),
            FIELD_REPLY_SERIAL => reply_serial = val.as_u32(),
            FIELD_DESTINATION => destination = val.as_str().map(str::to_owned),
            FIELD_SENDER => sender = val.as_str().map(str::to_owned),
            FIELD_SIGNATURE => {
                if let Some(s) = val.as_str() {
                    signature = s.to_owned();
                }
            }
            _ => {}
        }
    }

    let body_start = align_up(fields_end, 8);
    let mut bdec = Decoder::new(&frame[..body_start + body_len], body_start, big_endian);
    let body = if signature.is_empty() || body_len == 0 {
        Vec::new()
    } else {
        bdec.read_sequence(&signature)?
    };

    Ok(DbusMessage {
        msg_type,
        flags,
        serial,
        path,
        interface,
        member,
        error_name,
        reply_serial,
        destination,
        sender,
        signature,
        body,
        fds,
    })
}

pub fn resolve_session_bus_path() -> io::Result<PathBuf> {
    if let Ok(addr) = env::var("DBUS_SESSION_BUS_ADDRESS") {
        for entry in addr.split(';') {
            if let Some(rest) = entry.strip_prefix("unix:") {
                for kv in rest.split(',') {
                    if let Some(p) = kv.strip_prefix("path=") {
                        return Ok(PathBuf::from(p));
                    }
                }
            }
        }
    }
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(xdg).join("bus");
        if p.exists() {
            return Ok(p);
        }
    }
    let uid = unsafe { libc::geteuid() };
    let fallback = PathBuf::from(format!("/run/user/{uid}/bus"));
    if fallback.exists() {
        return Ok(fallback);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "cannot locate session D-Bus socket (set DBUS_SESSION_BUS_ADDRESS or XDG_RUNTIME_DIR)",
    ))
}

#[repr(C)]
union CmsgMultiFdBuf {
    align: libc::cmsghdr,
    bytes: [u8; 128],
}

fn recv_nonblocking_with_fds(
    fd: BorrowedFd<'_>,
    dst: &mut [u8],
    out_fds: &mut VecDeque<OwnedFd>,
) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: dst.as_mut_ptr().cast(),
        iov_len: dst.len(),
    };
    let mut cbuf = CmsgMultiFdBuf { bytes: [0; 128] };
    let mut hdr: libc::msghdr = unsafe { mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = unsafe { cbuf.bytes.as_mut_ptr().cast() };
    hdr.msg_controllen = mem::size_of::<CmsgMultiFdBuf>() as _;

    loop {
        let n = unsafe {
            libc::recvmsg(
                fd.as_raw_fd(),
                &mut hdr,
                libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&hdr);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_ptr = libc::CMSG_DATA(cmsg);
                    let data_start = data_ptr as usize - cmsg as usize;
                    let cmsg_len = (*cmsg).cmsg_len as usize;
                    if cmsg_len >= data_start + mem::size_of::<RawFd>() {
                        let count =
                            ((cmsg_len - data_start) / mem::size_of::<RawFd>()).min(MAX_ATTACHED_FDS);
                        for i in 0..count {
                            let mut raw: RawFd = -1;
                            ptr::copy_nonoverlapping(
                                data_ptr.add(i * mem::size_of::<RawFd>()),
                                &mut raw as *mut RawFd as *mut u8,
                                mem::size_of::<RawFd>(),
                            );
                            if raw >= 0 {
                                out_fds.push_back(OwnedFd::from_raw_fd(raw));
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
            }
        }
        if (hdr.msg_flags & libc::MSG_CTRUNC) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated SCM_RIGHTS control buffer on D-Bus socket",
            ));
        }
        return Ok(n as usize);
    }
}

pub struct DbusConn {
    stream: UnixStream,
    next_serial: u32,
    in_buf: Vec<u8>,
    in_fds: VecDeque<OwnedFd>,
    pending_msgs: VecDeque<DbusMessage>,
    out_buf: VecDeque<u8>,
    unique_name: String,
}

pub(crate) fn read_sasl_line(stream: &mut UnixStream) -> io::Result<String> {
    use io::Read;
    let mut bytes = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte)?;
        bytes.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
        if bytes.len() > 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "D-Bus SASL handshake line exceeds 4096 bytes",
            ));
        }
    }
    String::from_utf8(bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("non-UTF-8 SASL line: {e}")))
}

impl DbusConn {
    pub fn connect_session() -> io::Result<Self> {
        let path = resolve_session_bus_path()?;
        Self::connect_path(&path)
    }

    pub fn connect_path(path: &std::path::Path) -> io::Result<Self> {
        use io::Write;
        let mut stream = UnixStream::connect(path)?;
        stream.set_nonblocking(false)?;

        let uid_str = unsafe { libc::geteuid() }.to_string();
        let mut uid_hex = String::with_capacity(uid_str.len() * 2);
        for b in uid_str.bytes() {
            use std::fmt::Write as _;
            let _ = write!(&mut uid_hex, "{b:02x}");
        }

        stream.write_all(b"\0")?;
        stream.write_all(format!("AUTH EXTERNAL {uid_hex}\r\n").as_bytes())?;
        stream.flush()?;

        let line = read_sasl_line(&mut stream)?;
        if !line.starts_with("OK ") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("D-Bus AUTH EXTERNAL rejected: {}", line.trim()),
            ));
        }

        stream.write_all(b"NEGOTIATE_UNIX_FD\r\n")?;
        stream.flush()?;
        let line = read_sasl_line(&mut stream)?;
        if !line.starts_with("AGREE_UNIX_FD") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("D-Bus broker declined UNIX FD passing: {}", line.trim()),
            ));
        }

        stream.write_all(b"BEGIN\r\n")?;
        stream.flush()?;

        stream.set_nonblocking(true)?;
        let mut conn = Self {
            stream,
            next_serial: 1,
            in_buf: Vec::new(),
            in_fds: VecDeque::new(),
            pending_msgs: VecDeque::new(),
            out_buf: VecDeque::new(),
            unique_name: String::new(),
        };

        let hello_serial = conn.send_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
            "",
            &[],
        )?;
        let reply = conn.wait_reply_blocking(hello_serial, 5_000)?;
        let name = reply
            .body
            .first()
            .and_then(DbusValue::as_str)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty Hello() reply"))?
            .to_owned();
        conn.unique_name = name;
        Ok(conn)
    }

    pub fn unique_name(&self) -> &str {
        &self.unique_name
    }

    pub fn has_pending_write(&self) -> bool {
        !self.out_buf.is_empty()
    }
}

impl AsFd for DbusConn {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

impl DbusConn {

    pub fn send_call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        args: &[DbusValue],
    ) -> io::Result<u32> {
        let serial = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        let bytes = encode_method_call(
            serial,
            destination,
            path,
            interface,
            member,
            signature,
            args,
        )?;
        self.out_buf.extend(&bytes);
        self.flush()?;
        Ok(serial)
    }

    pub fn add_match(&mut self, rule: &str) -> io::Result<u32> {
        self.send_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "AddMatch",
            "s",
            &[DbusValue::String(rule.into())],
        )
    }

    pub fn flush(&mut self) -> io::Result<()> {
        use io::Write;
        while !self.out_buf.is_empty() {
            let slice = self.out_buf.as_slices().0;
            match self.stream.write(slice) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => {
                    self.out_buf.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn read_into_queue(&mut self) -> io::Result<bool> {
        let mut tmp = [0u8; 16384];
        let mut saw_eof = false;
        loop {
            match recv_nonblocking_with_fds(self.stream.as_fd(), &mut tmp, &mut self.in_fds) {
                Ok(0) => {
                    saw_eof = true;
                    break;
                }
                Ok(n) => self.in_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }

        while let Some((total, unix_fds)) = peek_frame_size(&self.in_buf)? {
            if self.in_fds.len() < unix_fds {
                break;
            }
            let frame: Vec<u8> = self.in_buf.drain(..total).collect();
            let fds: Vec<OwnedFd> = self.in_fds.drain(..unix_fds).collect();
            self.pending_msgs.push_back(decode_message(&frame, fds)?);
        }
        Ok(saw_eof)
    }

    /// Read any available non-blocking socket data and drain all queued D-Bus messages.
    pub fn poll_messages(&mut self) -> io::Result<Vec<DbusMessage>> {
        let saw_eof = self.read_into_queue()?;
        if saw_eof && self.pending_msgs.is_empty() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        Ok(self.pending_msgs.drain(..).collect())
    }

    pub fn has_queued_messages(&self) -> bool {
        !self.pending_msgs.is_empty()
    }

    pub fn wait_reply_blocking(&mut self, serial: u32, timeout_ms: i32) -> io::Result<DbusMessage> {
        self.wait_for_blocking(timeout_ms, |msg| {
            matches!(msg.msg_type, MSG_METHOD_RETURN | MSG_ERROR)
                && msg.reply_serial == Some(serial)
        })
    }

    pub fn wait_for_blocking(
        &mut self,
        timeout_ms: i32,
        mut pred: impl FnMut(&DbusMessage) -> bool,
    ) -> io::Result<DbusMessage> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let deadline = (timeout_ms >= 0).then(|| {
            std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms as u64)
        });

        loop {
            self.flush()?;
            let saw_eof = self.read_into_queue()?;
            if let Some(pos) = self.pending_msgs.iter().position(&mut pred) {
                let msg = self.pending_msgs.remove(pos).unwrap();
                if msg.msg_type == MSG_ERROR {
                    let detail = msg
                        .body
                        .first()
                        .and_then(DbusValue::as_str)
                        .unwrap_or("D-Bus error");
                    let name = msg.error_name.as_deref().unwrap_or("unknown");
                    return Err(io::Error::other(format!("{name}: {detail}")));
                }
                return Ok(msg);
            }
            if saw_eof {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }

            let ts = match deadline {
                Some(dl) => {
                    let Some(rem) = dl.checked_duration_since(std::time::Instant::now()) else {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out waiting for D-Bus reply",
                        ));
                    };
                    Some(Timespec {
                        tv_sec: rem.as_secs() as i64,
                        tv_nsec: i64::from(rem.subsec_nanos()),
                    })
                }
                None => None,
            };
            let mut flags = PollFlags::IN;
            if self.has_pending_write() {
                flags |= PollFlags::OUT;
            }
            let mut fds = [PollFd::new(&self.stream, flags)];
            match poll(&mut fds, ts.as_ref()) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for D-Bus reply",
                    ));
                }
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_empty_and_populated_vardicts_at_both_alignments() {
        let empty = DbusValue::Dict(BTreeMap::new());
        let mut populated_map = BTreeMap::new();
        populated_map.insert("persist_mode".into(), DbusValue::variant_u32(2));
        populated_map.insert(
            "mime_types".into(),
            DbusValue::variant_string_array(vec![
                "text/plain;charset=utf-8".into(),
                "image/png".into(),
            ]),
        );
        populated_map.insert("session_is_owner".into(), DbusValue::variant_bool(false));
        let populated = DbusValue::Dict(populated_map);

        // 1. `a{sv}` at offset 0 mod 8:
        let raw1 = encode_method_call(
            7,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.RemoteDesktop",
            "CreateSession",
            "a{sv}",
            std::slice::from_ref(&empty),
        )
        .unwrap();
        let msg1 = decode_message(&raw1, Vec::new()).unwrap();
        assert_eq!(msg1.serial, 7);
        assert_eq!(msg1.member.as_deref(), Some("CreateSession"));
        assert!(msg1.body[0].as_vardict().unwrap().is_empty());

        // 2. `oa{sv}` where `a{sv}` starts after an object path (testing 4-vs-8 byte padding):
        let raw2 = encode_method_call(
            8,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Clipboard",
            "SetSelection",
            "oa{sv}",
            &[
                DbusValue::ObjectPath("/org/freedesktop/portal/desktop/session/1_42/clip".into()),
                empty,
            ],
        )
        .unwrap();
        let msg2 = decode_message(&raw2, Vec::new()).unwrap();
        assert_eq!(
            msg2.body[0].as_str(),
            Some("/org/freedesktop/portal/desktop/session/1_42/clip")
        );
        assert!(msg2.body[1].as_vardict().unwrap().is_empty());

        let raw3 = encode_method_call(
            9,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Clipboard",
            "SetSelection",
            "oa{sv}",
            &[
                DbusValue::ObjectPath("/org/freedesktop/portal/desktop/session/1_42/clip".into()),
                populated,
            ],
        )
        .unwrap();
        let msg3 = decode_message(&raw3, Vec::new()).unwrap();
        let dict = msg3.body[1].as_vardict().unwrap();
        assert_eq!(dict.get("persist_mode").and_then(DbusValue::as_u32), Some(2));
        assert_eq!(
            dict.get("session_is_owner").and_then(DbusValue::as_bool),
            Some(false)
        );
        assert_eq!(
            dict.get("mime_types").and_then(DbusValue::as_string_vec),
            Some(vec![
                "text/plain;charset=utf-8".into(),
                "image/png".into()
            ])
        );
    }
}
