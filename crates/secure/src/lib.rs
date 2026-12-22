//! The secure transport between Vilicus machines: a Noise handshake run inside an existing
//! WebSocket connection, then every text message sealed into Binary frames. UI-free.
//!
//! The wire format is frozen, like channel version 1 (other builds read it):
//! - **First frame** (Binary, initiator → responder): the mode byte (1 = member, 2 = join), then
//!   Noise message 1. **Reply** (Binary): Noise message 2. A Text first frame is not secure
//!   at all: it is the token login.
//! - **Patterns:** `Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s` with the network key as the
//!   pre-shared key (member), `Noise_NN_25519_ChaChaPoly_BLAKE2s` (join); both with the
//!   prologue `vilicus secure 1`.
//! - **Join code** (join mode only, right after the Noise handshake, all three sealed): the
//!   initiator sends `commit:` + hex `sha256(n_i)`, the responder `nonce:` + hex `n_r`, the
//!   initiator `reveal:` + hex `n_i`, which the responder checks against the commitment (`n_i`,
//!   `n_r` = 32 random bytes each, 64 lowercase hex digits). The code is the first 4 bytes of
//!   `sha256(handshake hash ++ n_i ++ n_r)` as a big-endian u32, mod 1,000,000, as six digits.
//!   The commitment stops an attacker in the middle from grinding its ephemeral keys until the
//!   codes on both screens match: neither side's nonce can be chosen after seeing the other's.
//!   Members have no code.
//! - **Messages:** every later Binary frame is one Noise transport message, its plaintext a flag
//!   (0 = more follows, 1 = last) and at most 65,518 data bytes of the text. Each direction
//!   numbers its frames from 0 (the nonce). A text is at most 16 MiB.
//!
//! A relay forwards these Binary frames without opening them.

use std::fmt;
use std::sync::Arc;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use sha2::{Digest, Sha256};
use snow::{Builder, HandshakeState, StatelessTransportState};
use tokio_tungstenite::tungstenite::{Bytes, Error as WsError, Message, error::ProtocolError};

const PROLOGUE: &[u8] = b"vilicus secure 1";
const MEMBER_PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const JOIN_PATTERN: &str = "Noise_NN_25519_ChaChaPoly_BLAKE2s";
const MODE_MEMBER: u8 = 1;
const MODE_JOIN: u8 = 2;

/// The largest Noise message, so the largest frame.
const MAX_FRAME: usize = 65_535;
/// The authentication tag every transport message carries.
const TAG_LEN: usize = 16;
/// The data bytes of one chunk: 65,519 plaintext bytes (a full frame less the tag) less the flag.
const MAX_DATA: usize = MAX_FRAME - TAG_LEN - 1;
/// The largest text, sealed or gathered.
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const FLAG_MORE: u8 = 0;
const FLAG_LAST: u8 = 1;

/// The join exchange's three sealed texts: each is its prefix and 64 hex digits.
const COMMIT: &str = "commit:";
const NONCE: &str = "nonce:";
const REVEAL: &str = "reveal:";

/// The network's shared secret: the pre-shared key of every member connection.
///
/// Its bytes never reach `Debug` (it prints `NetworkKey(..)`); it has no `Display` and no
/// `Serialize`, so it is written out only on purpose, through [`NetworkKey::to_hex`].
#[derive(Clone, PartialEq, Eq)]
pub struct NetworkKey([u8; 32]);

impl NetworkKey {
    /// A new random key from the operating system.
    pub fn generate() -> NetworkKey {
        NetworkKey(random32().expect("the system's random number generator failed"))
    }

    /// The key as 64 lowercase hex digits, for the membership file.
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }

    /// The key from exactly 64 hex digits (either case); anything else is `None`.
    pub fn from_hex(text: &str) -> Option<NetworkKey> {
        parse_hex32(text).map(NetworkKey)
    }
}

impl fmt::Debug for NetworkKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NetworkKey(..)")
    }
}

/// Which handshake a connection runs.
#[derive(Clone, Copy, Debug)]
pub enum Mode<'a> {
    /// Between members: authenticated by the network key (`NNpsk0`).
    Member(&'a NetworkKey),
    /// A join: no key yet (`NN`); the people at both ends compare the code instead.
    Join,
}

impl<'a> Mode<'a> {
    fn byte(self) -> u8 {
        match self {
            Mode::Member(_) => MODE_MEMBER,
            Mode::Join => MODE_JOIN,
        }
    }

    /// The Noise builder for this mode: the pattern, the prologue and, for members, the key.
    fn builder(self) -> Result<Builder<'a>, SecureError> {
        let (pattern, psk) = match self {
            Mode::Member(key) => (MEMBER_PATTERN, Some(&key.0)),
            Mode::Join => (JOIN_PATTERN, None),
        };
        let builder = Builder::new(pattern.parse().map_err(handshake_error)?)
            .prologue(PROLOGUE)
            .map_err(handshake_error)?;
        match psk {
            Some(psk) => builder.psk(0, psk).map_err(handshake_error),
            None => Ok(builder),
        }
    }
}

/// The mode a Binary first frame asks for: `Some(1)` member, `Some(2)` join, else `None`.
pub fn mode_byte(first: &[u8]) -> Option<u8> {
    match first.first() {
        Some(&mode @ (MODE_MEMBER | MODE_JOIN)) => Some(mode),
        _ => None,
    }
}

/// An established secure connection, ready to split into its sending and receiving halves.
pub struct Session {
    /// A join's six digits, the same at both ends; empty for members, who have no code.
    pub code: String,
    sealer: Sealer,
    opener: Opener,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// The sending and the receiving half, for a writer and a reader that may live in different
    /// tasks. They share the transport; each counts its own direction's nonces, carrying on
    /// after any frames the handshake already sealed.
    pub fn into_halves(self) -> (Sealer, Opener) {
        (self.sealer, self.opener)
    }
}

/// The end of a finished Noise handshake: its hash, and both halves counting from nonce 0.
fn transport(handshake: HandshakeState) -> Result<(Vec<u8>, Sealer, Opener), SecureError> {
    let hash = handshake.get_handshake_hash().to_vec();
    let transport = Arc::new(
        handshake
            .into_stateless_transport_mode()
            .map_err(handshake_error)?,
    );
    let sealer = Sealer {
        transport: Arc::clone(&transport),
        nonce: 0,
    };
    let opener = Opener {
        transport,
        nonce: 0,
        gathered: Vec::new(),
    };
    Ok((hash, sealer, opener))
}

/// The sending half: turns texts into Binary frames.
pub struct Sealer {
    transport: Arc<StatelessTransportState>,
    nonce: u64,
}

impl Sealer {
    /// The frames that carry `text`, to be sent in order: one Noise transport message each,
    /// every one but the last flagged "more". An empty text is one frame. Over 16 MiB is
    /// `TooLarge`.
    pub fn seal(&mut self, text: &str) -> Result<Vec<Message>, SecureError> {
        let data = text.as_bytes();
        if data.len() > MAX_MESSAGE {
            return Err(SecureError::TooLarge);
        }
        let chunks: Vec<&[u8]> = if data.is_empty() {
            vec![&[]]
        } else {
            data.chunks(MAX_DATA).collect()
        };
        let last = chunks.len() - 1;
        chunks
            .into_iter()
            .enumerate()
            .map(|(i, chunk)| self.frame(if i == last { FLAG_LAST } else { FLAG_MORE }, chunk))
            .collect()
    }

    fn frame(&mut self, flag: u8, data: &[u8]) -> Result<Message, SecureError> {
        let mut plain = Vec::with_capacity(1 + data.len());
        plain.push(flag);
        plain.extend_from_slice(data);
        let mut frame = vec![0; plain.len() + TAG_LEN];
        let len = self
            .transport
            .write_message(self.nonce, &plain, &mut frame)
            .map_err(|e| SecureError::Protocol(format!("can't seal: {e}")))?;
        frame.truncate(len);
        self.nonce += 1;
        Ok(Message::Binary(frame.into()))
    }
}

/// The receiving half: opens Binary frames and gathers chunks into texts.
pub struct Opener {
    transport: Arc<StatelessTransportState>,
    nonce: u64,
    gathered: Vec<u8>,
}

impl Opener {
    /// Opens the next Binary frame: `Some(text)` once the last chunk of a text arrived, `None`
    /// while more is to come. A frame that fails to decrypt (tampered, truncated, out of order)
    /// is `Decrypt` and doesn't count; a missing or unknown flag or a text that isn't UTF-8 is
    /// `Protocol`; over 16 MiB gathered is `TooLarge`. After any error the connection is
    /// untrustworthy: close it.
    pub fn open(&mut self, frame: &[u8]) -> Result<Option<String>, SecureError> {
        if frame.len() > MAX_FRAME {
            return Err(SecureError::Decrypt);
        }
        let mut plain = vec![0; frame.len()];
        let len = self
            .transport
            .read_message(self.nonce, frame, &mut plain)
            .map_err(|_| SecureError::Decrypt)?;
        self.nonce += 1;
        let (flag, data) = match plain[..len].split_first() {
            Some((&flag @ (FLAG_MORE | FLAG_LAST), data)) => (flag, data),
            Some((flag, _)) => return Err(SecureError::Protocol(format!("unknown flag {flag}"))),
            None => return Err(SecureError::Protocol("a frame without its flag".into())),
        };
        if self.gathered.len() + data.len() > MAX_MESSAGE {
            self.gathered = Vec::new();
            return Err(SecureError::TooLarge);
        }
        self.gathered.extend_from_slice(data);
        if flag == FLAG_MORE {
            return Ok(None);
        }
        String::from_utf8(std::mem::take(&mut self.gathered))
            .map(Some)
            .map_err(|_| SecureError::Protocol("a text that isn't UTF-8".into()))
    }
}

/// Runs the initiator's handshake on an open WebSocket: sends the mode byte and Noise message 1
/// as one Binary frame, then reads the Binary reply (skipping pings and pongs). A join then
/// commits to its nonce, reads the responder's and reveals its own: two more frames out, one
/// in. Callers bound it with a timeout.
pub async fn initiate<S>(ws: &mut S, mode: Mode<'_>) -> Result<Session, SecureError>
where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    let (hash, mut sealer, mut opener) = noise_initiate(ws, mode).await?;
    let code = match mode {
        Mode::Member(_) => String::new(),
        Mode::Join => {
            let n_i = random32()?;
            let commitment = format!("{COMMIT}{}", hex(&sha256(&n_i)));
            send_sealed(ws, &mut sealer, &commitment).await?;
            let n_r = receive_part(ws, &mut opener, NONCE).await?;
            send_sealed(ws, &mut sealer, &format!("{REVEAL}{}", hex(&n_i))).await?;
            join_code(&hash, &n_i, &n_r)
        }
    };
    Ok(Session {
        code,
        sealer,
        opener,
    })
}

/// Runs the responder's handshake: `first` is the Binary first frame already read, and its mode
/// byte must be `mode`'s. Writes Noise message 2 as one Binary frame. A join then reads the
/// initiator's commitment, sends its own nonce and reads the reveal, so it waits on the other
/// end: callers bound it with a timeout. A reveal that doesn't match the commitment is
/// `Handshake("commitment mismatch")`. On any error the caller closes the connection.
pub async fn respond<S>(ws: &mut S, first: &[u8], mode: Mode<'_>) -> Result<Session, SecureError>
where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    let (hash, mut sealer, mut opener) = noise_respond(ws, first, mode).await?;
    let code = match mode {
        Mode::Member(_) => String::new(),
        Mode::Join => {
            let commitment = receive_part(ws, &mut opener, COMMIT).await?;
            let n_r = random32()?;
            send_sealed(ws, &mut sealer, &format!("{NONCE}{}", hex(&n_r))).await?;
            let n_i = receive_part(ws, &mut opener, REVEAL).await?;
            if sha256(&n_i) != commitment {
                return Err(SecureError::Handshake("commitment mismatch".into()));
            }
            join_code(&hash, &n_i, &n_r)
        }
    };
    Ok(Session {
        code,
        sealer,
        opener,
    })
}

/// The initiator's Noise handshake: its hash and the two halves.
async fn noise_initiate<S>(
    ws: &mut S,
    mode: Mode<'_>,
) -> Result<(Vec<u8>, Sealer, Opener), SecureError>
where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    let mut handshake = mode.builder()?.build_initiator().map_err(handshake_error)?;
    let mut buf = vec![0; MAX_FRAME];
    let len = handshake
        .write_message(&[], &mut buf)
        .map_err(handshake_error)?;
    let mut first = Vec::with_capacity(1 + len);
    first.push(mode.byte());
    first.extend_from_slice(&buf[..len]);
    ws.send(Message::Binary(first.into()))
        .await
        .map_err(ws_error)?;
    let reply = next_binary(ws).await?;
    handshake
        .read_message(&reply, &mut buf)
        .map_err(handshake_error)?;
    transport(handshake)
}

/// The responder's Noise handshake: its hash and the two halves. On an error nothing is written.
async fn noise_respond<S>(
    ws: &mut S,
    first: &[u8],
    mode: Mode<'_>,
) -> Result<(Vec<u8>, Sealer, Opener), SecureError>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    let message = match first.split_first() {
        Some((&byte, message)) if byte == mode.byte() => message,
        _ => {
            return Err(SecureError::Protocol(
                "the first frame asks for another mode".into(),
            ));
        }
    };
    let mut handshake = mode.builder()?.build_responder().map_err(handshake_error)?;
    let mut buf = vec![0; MAX_FRAME];
    handshake
        .read_message(message, &mut buf)
        .map_err(handshake_error)?;
    let len = handshake
        .write_message(&[], &mut buf)
        .map_err(handshake_error)?;
    buf.truncate(len);
    ws.send(Message::Binary(buf.into()))
        .await
        .map_err(ws_error)?;
    transport(handshake)
}

/// The join code: the first 4 bytes of `sha256(hash ++ n_i ++ n_r)` as a big-endian u32, mod
/// 1,000,000, as six digits.
fn join_code(hash: &[u8], n_i: &[u8; 32], n_r: &[u8; 32]) -> String {
    let digest = Sha256::new()
        .chain_update(hash)
        .chain_update(n_i)
        .chain_update(n_r)
        .finalize();
    let code = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{code:06}")
}

/// The next Binary frame during the handshake, skipping pings and pongs.
async fn next_binary<S>(ws: &mut S) -> Result<Bytes, SecureError>
where
    S: Stream<Item = Result<Message, WsError>> + Unpin,
{
    loop {
        match ws.next().await {
            Some(Ok(Message::Binary(frame))) => return Ok(frame),
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
            Some(Ok(Message::Text(_))) => {
                return Err(SecureError::Protocol(
                    "a Text frame during the handshake".into(),
                ));
            }
            Some(Ok(Message::Close(_))) | None => return Err(SecureError::Closed),
            Some(Err(e)) => return Err(ws_error(e)),
        }
    }
}

/// Seals `text` and sends its frames.
async fn send_sealed<S>(ws: &mut S, sealer: &mut Sealer, text: &str) -> Result<(), SecureError>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    for frame in sealer.seal(text)? {
        ws.feed(frame).await.map_err(ws_error)?;
    }
    ws.flush().await.map_err(ws_error)
}

/// The next sealed text of the join exchange, which must be `prefix` and 32 bytes in hex. That
/// is always one frame: anyone can open a join connection, so a text in parts is refused at its
/// first one instead of gathered.
async fn receive_part<S>(
    ws: &mut S,
    opener: &mut Opener,
    prefix: &str,
) -> Result<[u8; 32], SecureError>
where
    S: Stream<Item = Result<Message, WsError>> + Unpin,
{
    let frame = next_binary(ws).await?;
    opener
        .open(&frame)?
        .and_then(|text| parse_hex32(text.strip_prefix(prefix)?))
        .ok_or_else(|| SecureError::Protocol(format!("expected {prefix} in the join exchange")))
}

fn random32() -> Result<[u8; 32], SecureError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| SecureError::Handshake(format!("no random bytes: {e}")))?;
    Ok(bytes)
}

fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(2 * bytes.len());
    for &byte in bytes {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    hex
}

/// 32 bytes from exactly 64 hex digits (either case).
fn parse_hex32(text: &str) -> Option<[u8; 32]> {
    let text = text.as_bytes();
    if text.len() != 64 {
        return None;
    }
    let digit = |c: u8| char::from(c).to_digit(16).map(|d| d as u8);
    let mut bytes = [0; 32];
    for (byte, [high, low]) in bytes.iter_mut().zip(text.as_chunks::<2>().0) {
        *byte = (digit(*high)? << 4) | digit(*low)?;
    }
    Some(bytes)
}

/// Why a secure connection failed. No variant carries key material.
#[derive(Debug, PartialEq, Eq)]
pub enum SecureError {
    /// The handshake failed: a wrong key, a garbled handshake message, or a join's commitment
    /// that its reveal doesn't match.
    Handshake(String),
    /// The connection ended during the handshake.
    Closed,
    /// A frame failed to decrypt: tampered, truncated or out of order.
    Decrypt,
    /// A text over 16 MiB (or over a lower limit the receiver applies).
    TooLarge,
    /// The other end broke the format: a wrong mode byte, a Text frame during the handshake, a
    /// missing or unknown flag, a text that isn't UTF-8, a join exchange text out of order or
    /// malformed.
    Protocol(String),
}

impl fmt::Display for SecureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecureError::Handshake(why) => write!(f, "secure handshake failed: {why}"),
            SecureError::Closed => f.write_str("the connection closed during the secure handshake"),
            SecureError::Decrypt => f.write_str("a secure frame failed to decrypt"),
            SecureError::TooLarge => f.write_str("a secure message too large"),
            SecureError::Protocol(why) => write!(f, "secure protocol error: {why}"),
        }
    }
}

impl std::error::Error for SecureError {}

/// snow's errors name only what went wrong, never key bytes.
fn handshake_error(e: snow::Error) -> SecureError {
    SecureError::Handshake(e.to_string())
}

fn ws_error(e: WsError) -> SecureError {
    match e {
        WsError::ConnectionClosed
        | WsError::AlreadyClosed
        | WsError::Io(_)
        | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => SecureError::Closed,
        other => SecureError::Protocol(format!("WebSocket: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::DuplexStream;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    const MIB: usize = 1024 * 1024;
    /// The data bytes of one chunk, from the wire format: at most 65,519 plaintext bytes, of
    /// which the first is the flag.
    const CHUNK_DATA: usize = 65_519 - 1;

    type Ws = WebSocketStream<DuplexStream>;
    type Handshaken = Result<(Ws, Session), SecureError>;

    /// The two ends of an in-memory WebSocket connection: (client, server). No sockets.
    async fn ws_pair() -> (Ws, Ws) {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        (client, server)
    }

    /// The initiating end. On a failure the socket is dropped, which closes the connection.
    async fn dial(mut ws: Ws, mode: Mode<'_>) -> Handshaken {
        let session = initiate(&mut ws, mode).await?;
        Ok((ws, session))
    }

    /// The responding end, as a server runs it: read the Binary first frame, then respond.
    /// On a failure the socket is dropped, which closes the connection.
    async fn accept(mut ws: Ws, mode: Mode<'_>) -> Handshaken {
        let first = match ws.next().await {
            Some(Ok(Message::Binary(first))) => first,
            other => panic!("expected a Binary first frame, got {other:?}"),
        };
        assert_eq!(mode_byte(&first), Some(mode.byte()));
        let session = respond(&mut ws, &first, mode).await?;
        Ok((ws, session))
    }

    /// Runs both handshakes over one fresh connection: (initiator, responder).
    async fn connect(initiator: Mode<'_>, responder: Mode<'_>) -> (Handshaken, Handshaken) {
        let (client, server) = ws_pair().await;
        tokio::join!(dial(client, initiator), accept(server, responder))
    }

    /// One end of an established secure connection.
    struct End {
        ws: Ws,
        sealer: Sealer,
        opener: Opener,
    }

    impl End {
        fn new((ws, session): (Ws, Session)) -> End {
            let (sealer, opener) = session.into_halves();
            End { ws, sealer, opener }
        }
    }

    async fn send_text(ws: &mut Ws, sealer: &mut Sealer, text: &str) {
        for frame in sealer.seal(text).expect("seal") {
            ws.feed(frame).await.expect("send a frame");
        }
        ws.flush().await.expect("flush");
    }

    async fn receive_text(ws: &mut Ws, opener: &mut Opener) -> String {
        loop {
            match ws.next().await {
                Some(Ok(Message::Binary(frame))) => {
                    if let Some(text) = opener.open(&frame).expect("open") {
                        return text;
                    }
                }
                Some(Ok(other)) => panic!("expected a Binary frame, got {other:?}"),
                Some(Err(e)) => panic!("WebSocket error: {e}"),
                None => panic!("the connection ended"),
            }
        }
    }

    /// Sends `text` from one end over the WebSocket and returns what the other end opens.
    async fn carry(from: &mut End, to: &mut End, text: &str) -> String {
        let ((), received) = tokio::join!(
            send_text(&mut from.ws, &mut from.sealer, text),
            receive_text(&mut to.ws, &mut to.opener),
        );
        received
    }

    /// A sealed and opened pair over a fresh member connection: (a's sealer, b's opener).
    async fn halves() -> (Sealer, Opener) {
        let key = NetworkKey::generate();
        let (a, b) = connect(Mode::Member(&key), Mode::Member(&key)).await;
        let (sealer, _) = a.expect("initiator").1.into_halves();
        let (_, opener) = b.expect("responder").1.into_halves();
        (sealer, opener)
    }

    /// A frame sealed around any plaintext, bypassing `seal`'s chunk format.
    fn raw_frame(sealer: &mut Sealer, plain: &[u8]) -> Vec<u8> {
        let mut out = vec![0; plain.len() + TAG_LEN];
        let n = sealer
            .transport
            .write_message(sealer.nonce, plain, &mut out)
            .expect("encrypt");
        sealer.nonce += 1;
        out.truncate(n);
        out
    }

    fn frame_bytes(message: Message) -> Vec<u8> {
        match message {
            Message::Binary(bytes) => bytes.to_vec(),
            other => panic!("expected a Binary frame, got {other:?}"),
        }
    }

    fn text_of(len: usize) -> String {
        // Multi-byte characters too, so chunks split inside a character.
        "vilicus é ✓ "
            .chars()
            .cycle()
            .scan(0, |size, c| {
                *size += c.len_utf8();
                (*size <= len).then_some(c)
            })
            .collect()
    }

    fn assert_send<T: Send>(_: &T) {}

    #[tokio::test]
    async fn member_handshake_round_trips() {
        let key = NetworkKey::generate();
        let (a, b) = connect(Mode::Member(&key), Mode::Member(&key)).await;
        let (a, b) = (a.expect("initiator"), b.expect("responder"));
        assert_eq!(
            (a.1.code.as_str(), b.1.code.as_str()),
            ("", ""),
            "members have no code"
        );
        let (mut a, mut b) = (End::new(a), End::new(b));
        assert_send(&a.sealer);
        assert_send(&a.opener);

        for len in [10, 100_000, 3 * MIB] {
            let text = text_of(len);
            assert!(
                text.len() > len - 4,
                "text_of({len}) is {} bytes",
                text.len()
            );

            let received = carry(&mut a, &mut b, &text).await;
            assert!(
                received == text,
                "{len}: initiator to responder: {} bytes arrived",
                received.len()
            );
            let received = carry(&mut b, &mut a, &text).await;
            assert!(
                received == text,
                "{len}: responder to initiator: {} bytes arrived",
                received.len()
            );
        }
    }

    #[tokio::test]
    async fn wrong_key_fails_the_handshake() {
        let (right, wrong) = (NetworkKey::generate(), NetworkKey::generate());
        let (initiator, responder) = connect(Mode::Member(&wrong), Mode::Member(&right)).await;
        let responder = responder.map(|_| ());
        assert!(
            matches!(responder, Err(SecureError::Handshake(_))),
            "{responder:?}"
        );
        // The responder answers nothing and drops the connection.
        let initiator = initiator.map(|_| ());
        assert_eq!(initiator, Err(SecureError::Closed));

        // The errors name no key material.
        for e in [responder.unwrap_err(), initiator.unwrap_err()] {
            let shown = format!("{e} {e:?}");
            assert!(!shown.contains(&right.to_hex()) && !shown.contains(&wrong.to_hex()));
        }
    }

    #[tokio::test]
    async fn join_codes_match_without_a_key() {
        let (a, b) = connect(Mode::Join, Mode::Join).await;
        let (a, b) = (a.expect("initiator"), b.expect("responder"));
        let code = a.1.code.clone();
        assert_eq!(code, b.1.code);
        assert_eq!(code.len(), 6, "{code}");
        assert!(code.bytes().all(|c| c.is_ascii_digit()), "{code}");

        // The halves carry on after the frames the join exchange sealed.
        let (mut a, mut b) = (End::new(a), End::new(b));
        assert_eq!(
            carry(&mut a, &mut b, "after the code").await,
            "after the code"
        );
        assert_eq!(carry(&mut b, &mut a, "and back").await, "and back");

        // Fresh keys and nonces every time: a second join shows another code (1 in a million
        // that it doesn't).
        let (c, _) = connect(Mode::Join, Mode::Join).await;
        assert_ne!(code, c.expect("second join").1.code);
    }

    #[tokio::test]
    async fn a_tampered_frame_is_refused() {
        let (mut sealer, mut opener) = halves().await;
        let mut frames = sealer.seal("hello, other machine").expect("seal");
        assert_eq!(frames.len(), 1);
        let mut frame = frame_bytes(frames.remove(0));
        frame[3] ^= 0x01;
        assert_eq!(opener.open(&frame), Err(SecureError::Decrypt));
    }

    #[tokio::test]
    async fn a_truncated_or_unflagged_frame_is_refused() {
        let (mut sealer, mut opener) = halves().await;

        // A plaintext without its flag byte.
        let empty = raw_frame(&mut sealer, &[]);
        assert!(matches!(opener.open(&empty), Err(SecureError::Protocol(_))));
        // A flag that is neither "more" nor "last".
        let unknown = raw_frame(&mut sealer, &[7, b'x']);
        assert!(matches!(
            opener.open(&unknown),
            Err(SecureError::Protocol(_))
        ));
        // A last chunk whose text isn't UTF-8.
        let garbled = raw_frame(&mut sealer, &[1, b'o', 0xff, b'k']);
        assert!(matches!(
            opener.open(&garbled),
            Err(SecureError::Protocol(_))
        ));

        // A frame cut short, and frames shorter than the authentication tag.
        let frame = frame_bytes(sealer.seal("truncated").expect("seal").remove(0));
        assert_eq!(
            opener.open(&frame[..frame.len() - 1]),
            Err(SecureError::Decrypt)
        );
        assert_eq!(
            opener.open(&frame[..TAG_LEN - 1]),
            Err(SecureError::Decrypt)
        );
        assert_eq!(opener.open(&[]), Err(SecureError::Decrypt));
        // A refused frame doesn't use up its place: the intact frame still opens.
        assert_eq!(opener.open(&frame), Ok(Some("truncated".to_string())));
    }

    #[tokio::test]
    async fn too_large_is_refused() {
        let (mut sealer, mut opener) = halves().await;
        assert_eq!(
            sealer.seal(&"x".repeat(16 * MIB + 1)),
            Err(SecureError::TooLarge)
        );

        // Exactly 16 MiB is allowed: full chunks (65,519 plaintext bytes, so 65,535-byte
        // frames) and a short last one. It opens.
        let most = "y".repeat(16 * MIB);
        let frames = sealer.seal(&most).expect("seal 16 MiB");
        assert_eq!(frames.len(), (16 * MIB).div_ceil(CHUNK_DATA));
        let mut opened = None;
        for (i, frame) in frames.into_iter().enumerate() {
            let frame = frame_bytes(frame);
            if i < 16 * MIB / CHUNK_DATA {
                assert_eq!(frame.len(), 65_535, "frame {i}");
            }
            opened = opener.open(&frame).expect("open");
        }
        assert!(opened == Some(most), "16 MiB didn't arrive");

        // An opener gathering more than 16 MiB of "more" chunks refuses the chunk that goes
        // over (the 257th).
        let full_chunks = 16 * MIB / CHUNK_DATA; // 256 chunks, just under 16 MiB
        assert_eq!(full_chunks, 256);
        let mut chunk = vec![b'z'; 1 + CHUNK_DATA];
        chunk[0] = 0; // "more"
        for _ in 0..full_chunks {
            let frame = raw_frame(&mut sealer, &chunk);
            assert_eq!(opener.open(&frame), Ok(None));
        }
        let frame = raw_frame(&mut sealer, &chunk);
        assert_eq!(opener.open(&frame), Err(SecureError::TooLarge));
    }

    #[test]
    fn key_debug_hides_bytes() {
        let key = NetworkKey::generate();
        assert_eq!(format!("{key:?}"), "NetworkKey(..)");
        assert_eq!(
            format!("{:?}", Mode::Member(&key)),
            "Member(NetworkKey(..))"
        );

        let hex = key.to_hex();
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(NetworkKey::from_hex(&hex), Some(key.clone()));
        assert_eq!(NetworkKey::from_hex(&hex.to_uppercase()), Some(key.clone()));

        assert_eq!(NetworkKey::from_hex(""), None);
        assert_eq!(NetworkKey::from_hex(&hex[..62]), None);
        assert_eq!(NetworkKey::from_hex(&hex[..63]), None);
        assert_eq!(NetworkKey::from_hex(&format!("{hex}0")), None);
        assert_eq!(NetworkKey::from_hex(&format!("{hex}00")), None);
        assert_eq!(NetworkKey::from_hex(&"g".repeat(64)), None);
        assert_eq!(NetworkKey::from_hex(&format!("{}é", &hex[..62])), None);

        assert_ne!(NetworkKey::generate(), key);
    }

    #[test]
    fn mode_byte_reads_the_first_byte() {
        let key = NetworkKey::generate();
        assert_eq!(Mode::Member(&key).byte(), 1);
        assert_eq!(Mode::Join.byte(), 2);
        assert_eq!(mode_byte(&[1, 9, 9]), Some(1));
        assert_eq!(mode_byte(&[2]), Some(2));
        assert_eq!(mode_byte(&[]), None);
        assert_eq!(mode_byte(&[0, 1]), None);
        assert_eq!(mode_byte(&[3, 1]), None);
    }

    #[tokio::test]
    async fn respond_refuses_a_bad_first_frame() {
        let key = NetworkKey::generate();
        let (_client, mut server) = ws_pair().await;
        let refused = |r: Result<Session, SecureError>| r.map(|_| ());

        let empty = respond(&mut server, &[], Mode::Join).await;
        assert!(matches!(refused(empty), Err(SecureError::Protocol(_))));
        // A join's first frame offered to the member handshake, and the other way round.
        let join = respond(&mut server, &[2; 33], Mode::Member(&key)).await;
        assert!(matches!(refused(join), Err(SecureError::Protocol(_))));
        let member = respond(&mut server, &[1; 49], Mode::Join).await;
        assert!(matches!(refused(member), Err(SecureError::Protocol(_))));
        // Garbage after the right mode byte, too short or too long.
        for garbled in [
            &[1u8, 7, 7][..],
            &[1; 49][..],
            &[2; 3][..],
            &[2; 70_000][..],
        ] {
            let mode = if garbled[0] == 1 {
                Mode::Member(&key)
            } else {
                Mode::Join
            };
            let r = respond(&mut server, garbled, mode).await;
            assert!(
                matches!(refused(r), Err(SecureError::Handshake(_))),
                "{}",
                garbled.len()
            );
        }
    }

    /// Runs both ends together, within 10 s: a stalled exchange fails the test, never hangs it.
    async fn within<A, B>(a: A, b: B) -> (A::Output, B::Output)
    where
        A: Future,
        B: Future,
    {
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(a, b) })
            .await
            .expect("the exchange stalled")
    }

    /// A joiner that runs the Noise handshake and then sends `texts` sealed, in order, reading
    /// the responder's nonce after the first one. Returns its socket, kept open.
    async fn hand_joiner(mut ws: Ws, texts: Vec<String>) -> Ws {
        let (_, mut sealer, mut opener) = noise_initiate(&mut ws, Mode::Join)
            .await
            .expect("the Noise handshake");
        for (i, text) in texts.iter().enumerate() {
            send_sealed(&mut ws, &mut sealer, text).await.expect("send");
            if i == 0 && texts.len() > 1 {
                receive_part(&mut ws, &mut opener, NONCE)
                    .await
                    .expect("the responder's nonce");
            }
        }
        ws
    }

    #[tokio::test]
    async fn a_wrong_reveal_is_refused() {
        let committed = [0x11; 32];
        let revealed = [0x22; 32];
        let (client, server) = ws_pair().await;
        let texts = vec![
            format!("{COMMIT}{}", hex(&sha256(&committed))),
            format!("{REVEAL}{}", hex(&revealed)),
        ];
        let (_client, responder) =
            within(hand_joiner(client, texts), accept(server, Mode::Join)).await;
        assert_eq!(
            responder.map(|_| ()),
            Err(SecureError::Handshake("commitment mismatch".into()))
        );
    }

    #[tokio::test]
    async fn a_malformed_or_out_of_order_exchange_is_refused() {
        let commitment = format!("{COMMIT}{}", hex(&sha256(&[0x11; 32])));
        // What the responder reads first, in place of the commitment.
        for first in [
            format!("{REVEAL}{}", hex(&[0x11; 32])),
            format!("{NONCE}{}", hex(&[0x11; 32])),
            "commit:zz".to_string(),
            commitment[..commitment.len() - 1].to_string(),
            format!("{commitment}0"),
            String::new(),
        ] {
            let (client, server) = ws_pair().await;
            let (_client, responder) = within(
                hand_joiner(client, vec![first.clone()]),
                accept(server, Mode::Join),
            )
            .await;
            assert!(
                matches!(responder.map(|_| ()), Err(SecureError::Protocol(_))),
                "{first:?}"
            );
        }

        // The initiator reads a commitment where the responder's nonce belongs.
        let (client, mut server) = ws_pair().await;
        let member = async move {
            let first = next_binary(&mut server).await.expect("the first frame");
            let (_, mut sealer, _) = noise_respond(&mut server, &first, Mode::Join)
                .await
                .expect("the Noise handshake");
            send_sealed(&mut server, &mut sealer, &commitment)
                .await
                .expect("send");
            server
        };
        let (initiator, _server) = within(dial(client, Mode::Join), member).await;
        assert!(
            matches!(initiator.map(|_| ()), Err(SecureError::Protocol(_))),
            "the initiator took a commitment for a nonce"
        );
    }

    #[tokio::test]
    async fn a_join_exchange_text_in_parts_is_refused_at_its_first_part() {
        // The far end sends one part flagged "more" and then nothing: anyone may open a join
        // connection, so nothing is gathered for it, nor waited for.
        let (mut client, server) = ws_pair().await;
        let joiner = async move {
            let (_, mut sealer, _) = noise_initiate(&mut client, Mode::Join)
                .await
                .expect("the Noise handshake");
            let part = raw_frame(&mut sealer, b"\0commit:");
            client
                .send(Message::Binary(part.into()))
                .await
                .expect("send");
            client
        };
        let (_client, responder) = within(joiner, accept(server, Mode::Join)).await;
        assert!(
            matches!(responder.map(|_| ()), Err(SecureError::Protocol(_))),
            "the responder took a part"
        );

        let (client, mut server) = ws_pair().await;
        let member = async move {
            let first = next_binary(&mut server).await.expect("the first frame");
            let (_, mut sealer, _) = noise_respond(&mut server, &first, Mode::Join)
                .await
                .expect("the Noise handshake");
            let part = raw_frame(&mut sealer, b"\0nonce:");
            server
                .send(Message::Binary(part.into()))
                .await
                .expect("send");
            server
        };
        let (initiator, _server) = within(dial(client, Mode::Join), member).await;
        assert!(
            matches!(initiator.map(|_| ()), Err(SecureError::Protocol(_))),
            "the initiator took a part"
        );
    }

    #[test]
    fn the_code_depends_on_both_nonces() {
        let (hash, n_i, n_r) = ([1; 32], [2; 32], [3; 32]);
        let code = join_code(&hash, &n_i, &n_r);
        assert_eq!(code.len(), 6, "{code}");
        assert!(code.bytes().all(|c| c.is_ascii_digit()), "{code}");
        assert_eq!(join_code(&hash, &n_i, &n_r), code);
        assert_ne!(join_code(&[9; 32], &n_i, &n_r), code, "the hash");
        assert_ne!(join_code(&hash, &[9; 32], &n_r), code, "n_i");
        assert_ne!(join_code(&hash, &n_i, &[9; 32]), code, "n_r");
        assert_ne!(join_code(&hash, &n_r, &n_i), code, "the order");
    }

    #[test]
    fn the_join_code_is_pinned() {
        // Computed independently (.NET SHA-256): sha256(hash ++ n_i ++ n_r), the first 4 bytes
        // big-endian, mod 1,000,000.
        let hash: Vec<u8> = (0..32).collect();
        assert_eq!(join_code(&hash, &[0xa5; 32], &[0x5a; 32]), "165798");
        // Six digits with the leading zero.
        assert_eq!(join_code(&[8; 32], &[0xa5; 32], &[0x5a; 32]), "027131");
    }

    /// Both Noise messages and the handshake hash with fixed ephemeral keys, in hex: (first
    /// frame with its mode byte, reply, hash).
    fn transcript(mode: Mode<'_>) -> (String, String, String) {
        let (e_i, e_r) = ([0x01; 32], [0x02; 32]);
        let builder = || mode.builder().expect("builder");
        let mut initiator = builder()
            .fixed_ephemeral_key_for_testing_only(&e_i)
            .build_initiator()
            .expect("initiator");
        let mut responder = builder()
            .fixed_ephemeral_key_for_testing_only(&e_r)
            .build_responder()
            .expect("responder");
        let (mut message, mut payload) = (vec![0; MAX_FRAME], vec![0; MAX_FRAME]);
        let len = initiator
            .write_message(&[], &mut message)
            .expect("message 1");
        let mut first = vec![mode.byte()];
        first.extend_from_slice(&message[..len]);
        responder
            .read_message(&first[1..], &mut payload)
            .expect("read message 1");
        let len = responder
            .write_message(&[], &mut message)
            .expect("message 2");
        let reply = message[..len].to_vec();
        initiator
            .read_message(&reply, &mut payload)
            .expect("read message 2");
        assert_eq!(
            initiator.get_handshake_hash(),
            responder.get_handshake_hash()
        );
        (
            hex(&first),
            hex(&reply),
            hex(initiator.get_handshake_hash()),
        )
    }

    #[test]
    fn the_handshake_transcript_is_pinned() {
        // Recorded once from this code: they pin the mode bytes, the patterns, the prologue and
        // the pre-shared key position. A change here breaks every other build.
        let join = transcript(Mode::Join);
        let key = NetworkKey([0x33; 32]);
        let member = transcript(Mode::Member(&key));
        assert_eq!(join.0, JOIN_FIRST, "join first frame");
        assert_eq!(join.1, JOIN_REPLY, "join reply");
        assert_eq!(join.2, JOIN_HASH, "join hash");
        assert_eq!(member.0, MEMBER_FIRST, "member first frame");
        assert_eq!(member.1, MEMBER_REPLY, "member reply");
        assert_eq!(member.2, MEMBER_HASH, "member hash");
    }

    // Ephemeral keys [0x01; 32] (initiator) and [0x02; 32] (responder), member key [0x33; 32].
    // A first frame is the mode byte, then the initiator's ephemeral public key (and, for
    // members, the tag of the empty payload under the key); a reply is the responder's
    // ephemeral public key and its tag.
    const JOIN_FIRST: &str = "02a4e09292b651c278b9772c569f5fa9bb13d906b46ab68c9df9dc2b4409f8a209";
    const JOIN_REPLY: &str = "ce8d3ad1ccb633ec7b70c17814a5c76ecd029685050d344745ba05870e587d59\
                              189dd9e3b4aa5a0a545a87c0766f8aac";
    const JOIN_HASH: &str = "54c29adff8ed01c02e5b7277bf96fe2e33cf25b8a87dc8167a4ec867a3213647";
    const MEMBER_FIRST: &str = "01a4e09292b651c278b9772c569f5fa9bb13d906b46ab68c9df9dc2b4409f8a2\
                                09c5c3d74f91bf6fbbe90fc5c8d72d7ccb";
    const MEMBER_REPLY: &str = "ce8d3ad1ccb633ec7b70c17814a5c76ecd029685050d344745ba05870e587d59\
                                20b067cb6accc65dce5d9276dc3580b2";
    const MEMBER_HASH: &str = "20fc3dba27150b831473c32ce6b3cc1f3dd1b66da334a58d319991ac1fe5e0ba";
}
