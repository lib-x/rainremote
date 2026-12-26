use crate::{Error, proto};
use prost::Message;
use std::fmt;

macro_rules! packets {
    ($($name:ident = $tag:literal,)+) => {
        /// A complete message. Debug output never includes payloads or credentials.
        #[derive(Clone, PartialEq)]
        #[non_exhaustive]
        pub enum Packet {
            $(#[doc = concat!("RRP `", stringify!($name), "` payload.")]
            $name(proto::$name),)+
        }

        impl Packet {
            /// Seven-bit message type, without the fragmentation bit.
            #[must_use]
            pub fn tag(&self) -> u8 {
                match self { $(Self::$name(_) => $tag,)+ }
            }

            pub(crate) fn len(&self) -> usize {
                match self { $(Self::$name(m) => m.encoded_len(),)+ }
            }

            /// Protobuf payload without the transport header.
            #[must_use]
            pub fn encode(&self) -> Vec<u8> {
                match self { $(Self::$name(m) => m.encode_to_vec(),)+ }
            }

            /// Decode one reassembled payload. Unknown tags are ignored.
            ///
            /// # Errors
            /// Returns an error for oversized or malformed known messages.
            pub fn decode(tag: u8, payload: &[u8]) -> Result<Option<Self>, Error> {
                if payload.len() > crate::wire::limit(tag) { return Err(Error::TooLarge); }
                Ok(match tag {
                    $($tag => Some(Self::$name(proto::$name::decode(payload)?)),)+
                    _ => None,
                })
            }
        }

        impl fmt::Debug for Packet {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self { $(Self::$name(_) => f.write_str(stringify!($name)),)+ }
            }
        }

        $(impl From<proto::$name> for Packet {
            fn from(value: proto::$name) -> Self { Self::$name(value) }
        })+
    };
}
include!(concat!(env!("OUT_DIR"), "/packets.rs"));

macro_rules! redact {
    ($($name:ident),+) => {$(
        impl fmt::Debug for proto::$name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "([redacted])"))
            }
        }
    )+};
}
redact!(Login, Text, Clipboard, FileData, VideoFrame);
