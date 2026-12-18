//! The standard bincode length varint reserves 0xff. An old reader therefore
//! fails on the list itself, even when it is nested inside a larger delta.
use bincode::{
    Decode, Encode,
    config::{Config, Endianness, IntEncoding},
    de::Decoder,
    enc::Encoder,
    error::{DecodeError, EncodeError},
};
use serde::{Deserialize, Serialize};

const EXTENDED: u8 = 255;
const WITH_AUDIO: u8 = 1;
const INSTANCE_VIEW: u8 = 2;
const MAX_PLACEMENTS: usize = 16_384;
pub const AUDIO_CAPABILITY: &[u8] = b"fragments/audio1+placements/1";
pub const AUDIO_CAPABILITY_PATH: &str = "/capabilities/audio1";
pub const AUDIO_UPLOAD_PATH: &str = "/audio1/sync_new_anim";

// On its own a placement still has the historical geometry layout. Only the
// enclosing list can opt into carrying preferences, never silently drop one.
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Muted(pub bool);
impl Muted {
    pub fn is_default(&self) -> bool {
        !self.0
    }
}
impl Encode for Muted {
    fn encode<E: Encoder>(&self, _: &mut E) -> Result<(), EncodeError> {
        if self.0 {
            return Err(EncodeError::Other("muted placement requires its list"));
        }
        Ok(())
    }
}
impl<C> Decode<C> for Muted {
    fn decode<D: Decoder<Context = C>>(_: &mut D) -> Result<Self, DecodeError> {
        Ok(Self(false))
    }
}
bincode::impl_borrow_decode!(Muted);

pub(crate) trait Placement: Clone {
    const CAN_DEFER: bool;
    fn muted(&self) -> bool;
    fn set_muted(&mut self, value: bool);
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Placements<T> {
    pub items: Vec<T>,
    // Only the descriptor route (native bincode) has a deferred graph.
    #[serde(skip)]
    pub defer_to_instances: bool,
}
impl<T> From<Vec<T>> for Placements<T> {
    fn from(items: Vec<T>) -> Self {
        Self {
            items,
            defer_to_instances: false,
        }
    }
}
impl<T: Placement + Encode> Encode for Placements<T> {
    fn encode<E: Encoder>(&self, e: &mut E) -> Result<(), EncodeError> {
        if self.items.len() > MAX_PLACEMENTS {
            return Err(EncodeError::Other("placement limit"));
        }
        if !self.defer_to_instances && !self.items.iter().any(Placement::muted) {
            return self.items.encode(e);
        }
        if e.config().int_encoding() != IntEncoding::Variable
            || (self.defer_to_instances && !T::CAN_DEFER)
        {
            return Err(EncodeError::Other("unsupported placement encoding"));
        }
        EXTENDED.encode(e)?;
        (if self.defer_to_instances {
            INSTANCE_VIEW
        } else {
            WITH_AUDIO
        })
        .encode(e)?;
        self.items.len().encode(e)?;
        for item in &self.items {
            let mut plain = item.clone();
            plain.set_muted(false);
            plain.encode(e)?;
            item.muted().encode(e)?;
        }
        Ok(())
    }
}

impl<C, T: Placement + Decode<C>> Decode<C> for Placements<T> {
    fn decode<D: Decoder<Context = C>>(d: &mut D) -> Result<Self, DecodeError> {
        // Read a canonical varint without requiring lookahead from stream readers.
        // All supported counts fit in the one-byte or u16 forms.
        let (version, count) = if d.config().int_encoding() == IntEncoding::Variable {
            let first = u8::decode(d)?;
            let (version, first) = if first == EXTENDED {
                let v = u8::decode(d)?;
                if v != WITH_AUDIO && !(v == INSTANCE_VIEW && T::CAN_DEFER) {
                    return Err(DecodeError::Other("unknown audio placement version"));
                }
                (v, u8::decode(d)?)
            } else {
                (0, first)
            };
            let n = match first {
                0..=250 => usize::from(first),
                251 => {
                    let bytes = <[u8; 2]>::decode(d)?;
                    let value = if d.config().endianness() == Endianness::Little {
                        u16::from_le_bytes(bytes)
                    } else {
                        u16::from_be_bytes(bytes)
                    };
                    if value < 251 {
                        return Err(DecodeError::Other("noncanonical placement length"));
                    }
                    usize::from(value)
                }
                _ => return Err(DecodeError::LimitExceeded),
            };
            (version, n)
        } else {
            (0, usize::decode(d)?)
        };
        if count > MAX_PLACEMENTS {
            return Err(DecodeError::LimitExceeded);
        }
        d.claim_container_read::<T>(count)?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            d.unclaim_bytes_read(std::mem::size_of::<T>());
            let mut item = T::decode(d)?;
            if version != 0 {
                item.set_muted(bool::decode(d)?);
            }
            items.push(item);
        }
        if version == WITH_AUDIO && !items.iter().any(Placement::muted) {
            return Err(DecodeError::Other("empty mute extension"));
        }
        Ok(Self {
            items,
            defer_to_instances: version == INSTANCE_VIEW,
        })
    }
}
impl<'de, C, T: Placement + Decode<C>> bincode::BorrowDecode<'de, C> for Placements<T> {
    fn borrow_decode<D: bincode::de::BorrowDecoder<'de, Context = C>>(
        d: &mut D,
    ) -> Result<Self, DecodeError> {
        Self::decode(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompositionResourceData as Item, FragmentTransform2DData};
    use bincode::{config::standard, decode_from_slice, encode_to_vec};
    use uuid::Uuid;
    #[test]
    fn legacy_bytes_and_strict_extension_on_slices_and_streams() {
        let item = Item::new(Uuid::from_u128(2), [0., 0.], 2., 3.);
        let enc = |xs: Vec<Item>| encode_to_vec(Placements::from(xs), standard()).unwrap();
        let decode = |s: &[u8]| decode_from_slice::<Placements<Item>, _>(s, standard());
        for n in [0, 1, 250, 251, MAX_PLACEMENTS] {
            let plain = enc(vec![item.clone(); n]);
            assert_eq!(
                plain,
                encode_to_vec(
                    vec![(item.id().into_bytes(), item.transform()); n],
                    standard()
                )
                .unwrap()
            );
            assert_eq!(decode(&plain).unwrap().0.items.len(), n);
        }
        let bytes = enc(vec![item.clone().with_audio_muted(true), item]);
        assert!(
            decode_from_slice::<Vec<([u8; 16], FragmentTransform2DData)>, _>(&bytes, standard())
                .is_err()
        );
        let xs: Placements<Item> =
            bincode::decode_from_std_read(&mut bytes.as_slice(), standard()).unwrap();
        assert!(xs.items[0].audio_muted() && !xs.items[1].audio_muted());
        for n in 0..bytes.len() {
            assert!(decode(&bytes[..n]).is_err());
        }
        for bad in [
            &[255, 9, 1][..],
            &[255, 1, 0],
            &[251, 0, 0],
            &[251, 1, 64],
            &[252, 1, 0, 0, 0],
        ] {
            assert!(decode(bad).is_err());
        }
        let mut bad = bytes;
        *bad.last_mut().unwrap() = 2;
        assert!(decode(&bad).is_err());
    }
}
