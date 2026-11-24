// SPDX-License-Identifier: Apache-2.0
//! Borrowed JSON object fields, serialized directly to the session buffer.
use serde::{ser::SerializeMap, Serialize, Serializer};
pub(super) struct Member<T, R>(pub &'static str, pub T, pub R);
pub(super) trait Fields {
    fn fields<M: SerializeMap>(&self, map: &mut M) -> Result<(), M::Error>;
}
impl Fields for () {
    fn fields<M: SerializeMap>(&self, _: &mut M) -> Result<(), M::Error> {
        Ok(())
    }
}
impl<T: Serialize, R: Fields> Fields for Member<T, R> {
    fn fields<M: SerializeMap>(&self, map: &mut M) -> Result<(), M::Error> {
        map.serialize_entry(self.0, &self.1)?;
        self.2.fields(map)
    }
}
/// A member written only when it has a value: a schema that types it an object never reads `null`.
pub(super) struct Present<T, R>(pub &'static str, pub Option<T>, pub R);
impl<T: Serialize, R: Fields> Fields for Present<T, R> {
    fn fields<M: SerializeMap>(&self, map: &mut M) -> Result<(), M::Error> {
        if let Some(value) = &self.1 {
            map.serialize_entry(self.0, value)?;
        }
        self.2.fields(map)
    }
}
impl<T: Serialize, R: Fields> Serialize for Member<T, R> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(None)?;
        self.fields(&mut map)?;
        map.end()
    }
}
macro_rules! object {
    () => { () };
    ($key:literal => $value:expr $(, $rest:literal => $other:expr)* $(,)?) => {
        $crate::dialect::wire::Member($key,$value,$crate::dialect::wire::object!($($rest => $other),*))
    }
}
pub(super) use object;
pub(super) fn encode(out: &mut Vec<u8>, body: impl Serialize) -> &[u8] {
    out.clear();
    serde_json::to_writer(&mut *out, &body).expect("wire fields serialize into memory");
    out
}
