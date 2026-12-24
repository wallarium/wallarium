//! Frame envelopes: handshake, request/accept and result/error/offer/event.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Capability, ErrorBody, Event, Reply, Request, ShapeError, valid_label};

/// The protocol version this crate speaks: 4, with one `change` for everything
/// in the settings file (decision `architecture/one-settings-file`).
pub const PROTOCOL_VERSION: u32 = 4;

/// Version of the core: the small part of the protocol that programs outside
/// this repository rely on (`docs/user/control-socket.md`, decision
/// `protocol/core-contract`). It grows by fields, events and capabilities
/// without a new number, and does not follow [`PROTOCOL_VERSION`].
pub const CORE_VERSION: u32 = 1;

/// What the two ends of a connection agree on, with its version. On the wire a
/// member of the hello: `"protocol":4` or `"core":1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Contract {
    /// Everything, between the programs of one release.
    Protocol(u32),
    /// The core, for any program and any release.
    Core(u32),
}

impl Contract {
    /// The whole protocol as this crate speaks it.
    pub const PROTOCOL: Self = Self::Protocol(PROTOCOL_VERSION);
    /// The core as this crate speaks it.
    pub const CORE: Self = Self::Core(CORE_VERSION);

    fn of(protocol: Option<u32>, core: Option<u32>) -> Result<Self, ShapeError> {
        match (protocol, core) {
            (Some(version), None) => Ok(Self::Protocol(version)),
            (None, Some(version)) => Ok(Self::Core(version)),
            _ => Err(ShapeError("hello needs exactly one of protocol, core")),
        }
    }
}

impl std::fmt::Display for Contract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(version) => write!(f, "protocol {version}"),
            Self::Core(version) => write!(f, "core {version}"),
        }
    }
}

/// Upper bound on announced capabilities.
const MAX_CAPABILITIES: usize = 64;

/// Client handshake: `{"hello":{"protocol":4,"client":"name/version"}}`, or
/// with `"core":1` in place of the protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawClientHello")]
pub struct ClientHello {
    /// What the client speaks.
    #[serde(flatten)]
    pub contract: Contract,
    /// Client name and version for diagnostics, 1..=128 bytes.
    pub client: String,
}

impl ClientHello {
    /// A hello for [`PROTOCOL_VERSION`].
    pub fn new(client: impl Into<String>) -> Self {
        Self::speaking(Contract::PROTOCOL, client)
    }

    /// A hello for `contract`.
    pub fn speaking(contract: Contract, client: impl Into<String>) -> Self {
        Self {
            contract,
            client: client.into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClientHello {
    protocol: Option<u32>,
    core: Option<u32>,
    client: String,
}

impl TryFrom<RawClientHello> for ClientHello {
    type Error = ShapeError;

    fn try_from(raw: RawClientHello) -> Result<Self, ShapeError> {
        if !valid_label(&raw.client) {
            return Err(ShapeError(
                "hello client must be 1..=128 bytes without control characters",
            ));
        }
        Ok(Self {
            contract: Contract::of(raw.protocol, raw.core)?,
            client: raw.client,
        })
    }
}

/// Server handshake reply with the implemented capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawServerHello")]
pub struct ServerHello {
    /// What the connection speaks: what the client asked for.
    #[serde(flatten)]
    pub contract: Contract,
    /// Server name and version for diagnostics, 1..=128 bytes.
    pub server: String,
    /// Optional features the manager executes.
    pub capabilities: Vec<Capability>,
}

impl ServerHello {
    /// Whether the manager announced `capability`.
    pub fn supports(&self, capability: &Capability) -> bool {
        self.capabilities.contains(capability)
    }
}

#[derive(Deserialize)]
struct RawServerHello {
    protocol: Option<u32>,
    core: Option<u32>,
    server: String,
    capabilities: Vec<String>,
}

impl TryFrom<RawServerHello> for ServerHello {
    type Error = ShapeError;

    fn try_from(raw: RawServerHello) -> Result<Self, ShapeError> {
        if !valid_label(&raw.server) {
            return Err(ShapeError(
                "hello server must be 1..=128 bytes without control characters",
            ));
        }
        if raw.capabilities.len() > MAX_CAPABILITIES {
            return Err(ShapeError("too many capabilities"));
        }
        Ok(Self {
            contract: Contract::of(raw.protocol, raw.core)?,
            server: raw.server,
            // A newer manager may announce more: that takes nothing away.
            capabilities: raw
                .capabilities
                .iter()
                .filter_map(|name| name.parse().ok())
                .collect(),
        })
    }
}

/// Inclusive range of supported protocol versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProtocolRange {
    /// Lowest supported version.
    pub min: u32,
    /// Highest supported version.
    pub max: u32,
}

/// A two-phase commit proposal. Nothing is committed until the client accepts it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    /// Token the client echoes in `accept`.
    pub token: u64,
    /// Human-readable meaning of the commit; informational only.
    pub meaning: String,
}

/// Any frame a client sends.
///
/// Wire forms: `{"hello":{…}}`, `{"id":7,"request":{"type":…}}`, `{"id":7,"accept":42}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawClientFrameIn", into = "RawClientFrame")]
pub enum ClientFrame {
    /// Handshake; the first frame of a connection.
    Hello(ClientHello),
    /// A command.
    Request {
        /// Client-chosen correlation id, echoed by the manager.
        id: u64,
        /// The command.
        request: Request,
    },
    /// Acceptance of an offer, sent at most once.
    Accept {
        /// Id of the offered request.
        id: u64,
        /// The offer token.
        token: u64,
    },
}

#[derive(Serialize)]
struct RawClientFrame {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hello: Option<ClientHello>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request: Option<Request>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accept: Option<u64>,
}

/// What the manager reads: the request stays raw JSON until its shared
/// structs passed the unknown-field check ([`super::strict`]).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClientFrameIn {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    hello: Option<ClientHello>,
    #[serde(default)]
    request: Option<Value>,
    #[serde(default)]
    accept: Option<u64>,
}

/// Why a client frame is refused.
#[derive(Debug)]
pub(crate) struct FrameError(String);

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<ShapeError> for FrameError {
    fn from(error: ShapeError) -> Self {
        Self(error.0.to_owned())
    }
}

impl TryFrom<RawClientFrameIn> for ClientFrame {
    type Error = FrameError;

    fn try_from(raw: RawClientFrameIn) -> Result<Self, FrameError> {
        let request = raw
            .request
            .map(|request| {
                super::strict::check_request(&request)?;
                serde_json::from_value::<Request>(request)
                    .map_err(|error| FrameError(error.to_string()))
            })
            .transpose()?;
        Ok(match (raw.id, raw.hello, request, raw.accept) {
            (None, Some(hello), None, None) => Self::Hello(hello),
            (Some(id), None, Some(request), None) => Self::Request { id, request },
            (Some(id), None, None, Some(token)) => Self::Accept { id, token },
            (Some(_), Some(_), None, None) => return Err(ShapeError("hello carries no id").into()),
            (None, None, Some(_), None) | (None, None, None, Some(_)) => {
                return Err(ShapeError("request and accept require an id").into());
            }
            _ => {
                return Err(
                    ShapeError("client frame needs exactly one of hello, request, accept").into(),
                );
            }
        })
    }
}

impl From<ClientFrame> for RawClientFrame {
    fn from(frame: ClientFrame) -> Self {
        let mut raw = Self {
            id: None,
            hello: None,
            request: None,
            accept: None,
        };
        match frame {
            ClientFrame::Hello(hello) => raw.hello = Some(hello),
            ClientFrame::Request { id, request } => {
                raw.id = Some(id);
                raw.request = Some(request);
            }
            ClientFrame::Accept { id, token } => {
                raw.id = Some(id);
                raw.accept = Some(token);
            }
        }
        raw
    }
}

/// Any frame the manager sends on a control connection.
///
/// Wire forms: `{"hello":{…}}`, `{"id":7,"result":{"type":…}}`,
/// `{"id":7,"error":{…}}` (no `id` only before a request was read),
/// `{"id":7,"offer":{…}}`, `{"event":{"type":…}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawServerFrame", into = "RawServerFrame")]
pub enum ServerFrame {
    /// Handshake reply.
    Hello(ServerHello),
    /// Final successful reply to a request.
    Result {
        /// Id of the request.
        id: u64,
        /// The typed reply.
        reply: Reply,
    },
    /// Refusal or failure. `id` is `None` only for a refusal before a request was read.
    Error {
        /// Id of the request, if one was read.
        id: Option<u64>,
        /// Code and message.
        error: ErrorBody,
    },
    /// Two-phase commit proposal for a request.
    Offer {
        /// Id of the request.
        id: u64,
        /// The proposal.
        offer: Offer,
    },
    /// Subscription event.
    Event(Event),
}

#[derive(Serialize, Deserialize)]
struct RawServerFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hello: Option<ServerHello>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Reply>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offer: Option<Offer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event: Option<Event>,
}

impl TryFrom<RawServerFrame> for ServerFrame {
    type Error = ShapeError;

    fn try_from(raw: RawServerFrame) -> Result<Self, ShapeError> {
        let payloads = usize::from(raw.hello.is_some())
            + usize::from(raw.result.is_some())
            + usize::from(raw.error.is_some())
            + usize::from(raw.offer.is_some())
            + usize::from(raw.event.is_some());
        if payloads != 1 {
            return Err(ShapeError(
                "server frame needs exactly one of hello, result, error, offer, event",
            ));
        }
        if let Some(error) = raw.error {
            return Ok(Self::Error { id: raw.id, error });
        }
        match (raw.id, raw.hello, raw.result, raw.offer, raw.event) {
            (None, Some(hello), ..) => Ok(Self::Hello(hello)),
            (Some(id), _, Some(reply), ..) => Ok(Self::Result { id, reply }),
            (Some(id), _, _, Some(offer), _) => Ok(Self::Offer { id, offer }),
            (None, _, _, _, Some(event)) => Ok(Self::Event(event)),
            (Some(_), Some(_), ..) | (Some(_), _, _, _, Some(_)) => {
                Err(ShapeError("hello and event carry no id"))
            }
            _ => Err(ShapeError("result and offer require an id")),
        }
    }
}

impl From<ServerFrame> for RawServerFrame {
    fn from(frame: ServerFrame) -> Self {
        let mut raw = Self {
            id: None,
            hello: None,
            result: None,
            error: None,
            offer: None,
            event: None,
        };
        match frame {
            ServerFrame::Hello(hello) => raw.hello = Some(hello),
            ServerFrame::Result { id, reply } => {
                raw.id = Some(id);
                raw.result = Some(reply);
            }
            ServerFrame::Error { id, error } => {
                raw.id = id;
                raw.error = Some(error);
            }
            ServerFrame::Offer { id, offer } => {
                raw.id = Some(id);
                raw.offer = Some(offer);
            }
            ServerFrame::Event(event) => raw.event = Some(event),
        }
        raw
    }
}
