// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! A FRAME READ FOR THE METER, NOT FOR ITS PAYLOAD.

use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;

/// The most values (every string, number, member name, object and array) one frame is read into:
/// a frame of more is not read at all, so a hostile frame of tiny members cannot be multiplied in
/// memory before anything judges it. Far above any frame a dialect writes.
pub const MAX_LITE_NODES: usize = 1 << 16;

/// One JSON value, read as a whole-frame `serde_json::Value` read takes it, with its strings
/// borrowed from the frame where they hold no escape.
#[derive(Debug)]
pub enum Lite<'a> {
    /// A string.
    Str(Cow<'a, str>),
    /// An object's members, in the order written.
    Obj(Vec<(Cow<'a, str>, Lite<'a>)>),
    /// An array.
    Arr(Vec<Lite<'a>>),
    /// JSON `null` (ProtoJSON reads a null field as unset).
    Null,
    /// A boolean.
    Bool(bool),
    /// A number, where the reader hands it as one (a reader with `serde_json/arbitrary_precision`
    /// hands it as its one-member token object instead: [`Lite::count`] reads both).
    Num(serde_json::Number),
}

impl<'a> Lite<'a> {
    /// `frame` read whole; `None` where a `Value` read of it fails, or where it holds more than
    /// [`MAX_LITE_NODES`] values.
    #[must_use]
    pub fn read(frame: &'a [u8]) -> Option<Self> {
        #[cfg(test)]
        crate::counts::bump(&crate::counts::LITE_READS);
        let budget = Cell::new(MAX_LITE_NODES);
        let mut de = serde_json::Deserializer::from_slice(frame);
        let lite = LiteSeed(&budget).deserialize(&mut de).ok()?;
        de.end().ok()?;
        Some(lite)
    }

    /// The one member `key` of an object: `Err` where the object names it more than once (a reader
    /// that keeps the first and one that keeps the last would read the frame differently).
    pub fn only(&self, key: &str) -> Result<Option<&Lite<'a>>, Ambiguous> {
        let Lite::Obj(members) = self else {
            return Ok(None);
        };
        let mut named = members.iter().filter(|(k, _)| k == key).map(|(_, v)| v);
        let first = named.next();
        if named.next().is_some() {
            return Err(Ambiguous);
        }
        Ok(first)
    }

    /// The member `key` of an object, the last one written, as `Value::get` answers.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Lite<'a>> {
        match self {
            Lite::Obj(members) => members.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The string member `key` of an object; empty where there is none.
    #[must_use]
    pub fn str_at(&self, key: &str) -> &str {
        match self.get(key) {
            Some(Lite::Str(s)) => s,
            _ => "",
        }
    }

    /// An object's member names; `None` when this is not an object.
    #[must_use]
    pub fn keys(&self) -> Option<impl Iterator<Item = &str>> {
        match self {
            Lite::Obj(members) => Some(members.iter().map(|(k, _)| &**k)),
            _ => None,
        }
    }

    /// The two readings a whole-frame `serde_json::Value` read gives this value as a number
    /// (`as_u64`, `as_f64`); `None` when it is no number. A reader with
    /// `serde_json/arbitrary_precision` hands a number as its one-member token object, whose
    /// digits are read here as that feature's `Number` reads them.
    #[must_use]
    pub fn as_number(&self) -> Option<(Option<u64>, Option<f64>)> {
        match self {
            Lite::Num(n) => Some((n.as_u64(), n.as_f64())),
            _ => self.token_digits().map(|digits| {
                (
                    digits.parse::<u64>().ok(),
                    digits.parse::<f64>().ok().filter(|f| f.is_finite()),
                )
            }),
        }
    }

    /// The digits of a number an `arbitrary_precision` reader handed as its token object.
    fn token_digits(&self) -> Option<&str> {
        match self {
            Lite::Obj(members) => match members.first() {
                Some((k, Lite::Str(digits))) if k == NUMBER_TOKEN => Some(digits.as_ref()),
                _ => None,
            },
            _ => None,
        }
    }
}

/// The member name `serde_json/arbitrary_precision` hands a number under, as a one-member object.
const NUMBER_TOKEN: &str = "$serde_json::private::Number";

/// A value as a whole-frame `serde_json::Value` read would print it (compact; an object's members
/// in name order, the last one written under each name), cut at `.1` characters: the spelling a
/// log line names an unreadable value by, written without building the `Value`.
#[derive(Clone, Copy)]
pub struct Spelled<'l, 'a>(pub &'l Lite<'a>, pub usize);

impl fmt::Display for Spelled<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        spell(self.0, &mut Cut { f, left: self.1 })
    }
}

/// A formatter that keeps the first `left` characters written to it and drops the rest.
struct Cut<'f, 'g> {
    f: &'f mut fmt::Formatter<'g>,
    left: usize,
}

impl fmt::Write for Cut<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.left == 0 {
            return Ok(());
        }
        let end = s.char_indices().nth(self.left).map_or(s.len(), |(i, _)| i);
        let kept = &s[..end];
        self.left -= kept.chars().count();
        self.f.write_str(kept)
    }
}

/// Write `v` as `serde_json` prints the `Value` it reads it as.
fn spell(v: &Lite<'_>, w: &mut Cut<'_, '_>) -> fmt::Result {
    use fmt::Write as _;
    if w.left == 0 {
        return Ok(());
    }
    match v {
        Lite::Null => w.write_str("null"),
        Lite::Bool(b) => w.write_str(if *b { "true" } else { "false" }),
        Lite::Num(n) => write!(w, "{n}"),
        Lite::Str(s) => spell_str(s, w),
        Lite::Arr(items) => {
            w.write_char('[')?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    w.write_char(',')?;
                }
                spell(item, w)?;
            }
            w.write_char(']')
        }
        Lite::Obj(members) => {
            if let Some(digits) = v.token_digits() {
                return w.write_str(digits);
            }
            w.write_char('{')?;
            let mut prev: Option<&str> = None;
            loop {
                // The least name past `prev`, and the last member written under it.
                let mut next: Option<(&str, &Lite<'_>)> = None;
                for (k, value) in members {
                    let k: &str = k;
                    if prev.is_some_and(|p| k <= p) {
                        continue;
                    }
                    match next {
                        Some((least, _)) if k > least => {}
                        _ => next = Some((k, value)),
                    }
                }
                let Some((k, value)) = next else {
                    break;
                };
                if prev.is_some() {
                    w.write_char(',')?;
                }
                spell_str(k, w)?;
                w.write_char(':')?;
                spell(value, w)?;
                if w.left == 0 {
                    return Ok(());
                }
                prev = Some(k);
            }
            w.write_char('}')
        }
    }
}

/// Write `s` as a JSON string, escaped as `serde_json` escapes it.
fn spell_str(s: &str, w: &mut Cut<'_, '_>) -> fmt::Result {
    use fmt::Write as _;
    w.write_char('"')?;
    let mut from = 0;
    for (i, b) in s.bytes().enumerate() {
        let escape = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            0x09 => "\\t",
            0x0a => "\\n",
            0x0c => "\\f",
            0x0d => "\\r",
            0x00..=0x1f => "",
            _ => continue,
        };
        w.write_str(&s[from..i])?;
        if escape.is_empty() {
            write!(w, "\\u00{b:02x}")?;
        } else {
            w.write_str(escape)?;
        }
        from = i + 1;
    }
    w.write_str(&s[from..])?;
    w.write_char('"')
}

/// An object names a member more than once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ambiguous;

impl<'de> Deserialize<'de> for Lite<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let budget = Cell::new(MAX_LITE_NODES);
        LiteSeed(&budget).deserialize(d)
    }
}

/// One value read under a frame's shared budget of values ([`MAX_LITE_NODES`]).
struct LiteSeed<'b>(&'b Cell<usize>);

impl<'de> DeserializeSeed<'de> for LiteSeed<'_> {
    type Value = Lite<'de>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(LiteVisitor(self.0))
    }
}

struct LiteVisitor<'b>(&'b Cell<usize>);

impl LiteVisitor<'_> {
    /// Spend one value of the frame's budget, or refuse the frame once it is spent.
    fn spend<E: Error>(&self) -> Result<(), E> {
        match self.0.get().checked_sub(1) {
            Some(left) => {
                self.0.set(left);
                Ok(())
            }
            None => Err(E::custom("a frame of more values than the meter reads")),
        }
    }
}

impl<'de> Visitor<'de> for LiteVisitor<'_> {
    type Value = Lite<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_borrowed_str<E: Error>(self, v: &'de str) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Str(Cow::Borrowed(v)))
    }

    fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Str(Cow::Owned(v.to_owned())))
    }

    fn visit_string<E: Error>(self, v: String) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Str(Cow::Owned(v)))
    }

    fn visit_bool<E: Error>(self, v: bool) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Bool(v))
    }

    fn visit_i64<E: Error>(self, v: i64) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Num(v.into()))
    }

    fn visit_u64<E: Error>(self, v: u64) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Num(v.into()))
    }

    fn visit_f64<E: Error>(self, v: f64) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        serde_json::Number::from_f64(v)
            .map(Lite::Num)
            .ok_or_else(|| E::custom("a number JSON cannot hold"))
    }

    fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        self.spend::<A::Error>()?;
        let mut out = Vec::new();
        while let Some(v) = seq.next_element_seed(LiteSeed(self.0))? {
            out.push(v);
        }
        Ok(Lite::Arr(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        self.spend::<A::Error>()?;
        let mut out = Vec::new();
        while let Some(k) = map.next_key_seed(LiteSeed(self.0))? {
            let Lite::Str(k) = k else {
                return Err(A::Error::custom("a member name that is not a string"));
            };
            let v = map.next_value_seed(LiteSeed(self.0))?;
            out.push((k, v));
        }
        Ok(Lite::Obj(out))
    }
}

/// A frame's top-level member names and its `type` (the last one written, where that is a
/// string), read leniently: what a far-end frame says it is before anything reads what it carries.
/// The tests' reading: the door reads a head through [`head_type`] or [`head_of`], keeping no name.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct Head<'a> {
    /// Whether a top-level member names one of the names the head was read for.
    pub named: bool,
    /// The `type` member, where the last one written is a string.
    pub ty: Option<Cow<'a, str>>,
}

#[cfg(test)]
impl<'a> Head<'a> {
    /// `frame`'s head, asked after no member name; `None` when it is not a JSON object.
    #[must_use]
    pub fn read(frame: &'a [u8]) -> Option<Self> {
        Self::read_naming(frame, &[])
    }

    /// `frame`'s head, [`Head::named`] answering whether a top-level member is one of `names`;
    /// `None` when it is not a JSON object.
    #[must_use]
    pub fn read_naming(frame: &'a [u8], names: &[&str]) -> Option<Self> {
        #[cfg(test)]
        crate::counts::bump(&crate::counts::HEAD_READS);
        head_of(
            frame,
            Named {
                names,
                count: 0,
                any: false,
            },
        )
        .map(|(keys, ty)| Head {
            named: keys.any,
            ty,
        })
    }
}

/// A frame head's `type` alone: the same read as the tests' `Head::read` (the same refusals, the same `type`), with the
/// member names counted rather than kept, so a frame's head is read without allocating.
#[must_use]
pub fn head_type(frame: &[u8]) -> Option<Option<Cow<'_, str>>> {
    head_of::<Counted>(frame).map(|(_, ty)| ty)
}

/// What a head read does with each top-level member name, in the order written.
pub(crate) trait HeadKeys<'a>: Default {
    /// One more member name.
    fn push(&mut self, key: Cow<'a, str>);
    /// How many member names were pushed.
    fn count(&self) -> usize;
}

#[cfg(test)]
impl<'a> HeadKeys<'a> for Vec<Cow<'a, str>> {
    fn push(&mut self, key: Cow<'a, str>) {
        Vec::push(self, key);
    }
    fn count(&self) -> usize {
        self.len()
    }
}

/// Member names counted, not kept.
#[derive(Default)]
pub(crate) struct Counted(usize);

impl<'a> HeadKeys<'a> for Counted {
    fn push(&mut self, _: Cow<'a, str>) {
        self.0 += 1;
    }
    fn count(&self) -> usize {
        self.0
    }
}

/// `frame`'s head, its member names handed to `K`; `None` when it is not a JSON object.
pub(crate) fn head_of<'a, K: HeadKeys<'a>>(frame: &'a [u8]) -> Option<(K, Option<Cow<'a, str>>)> {
    serde_json::from_slice::<HeadOf<'a, K>>(frame)
        .ok()
        .map(|h| (h.keys, h.ty))
}

/// A head read whose member names go to `K`.
struct HeadOf<'a, K> {
    keys: K,
    ty: Option<Cow<'a, str>>,
}

impl<'de, K: HeadKeys<'de>> Deserialize<'de> for HeadOf<'de, K> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_map(HeadVisitor(std::marker::PhantomData))
    }
}

struct HeadVisitor<K>(std::marker::PhantomData<K>);

impl<'de, K: HeadKeys<'de>> Visitor<'de> for HeadVisitor<K> {
    type Value = HeadOf<'de, K>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut head = HeadOf {
            keys: K::default(),
            ty: None,
        };
        while let Some(k) = map.next_key::<Lite<'de>>()? {
            let Lite::Str(k) = k else {
                return Err(A::Error::custom("a member name that is not a string"));
            };
            if k == "type" {
                head.ty = match map.next_value::<Lite<'de>>()? {
                    Lite::Str(t) => Some(t),
                    _ => None,
                };
            } else {
                map.next_value::<IgnoredAny>()?;
            }
            if head.keys.count() >= MAX_LITE_NODES {
                return Err(A::Error::custom("too many frame members"));
            }
            head.keys.push(k);
        }
        Ok(head)
    }
}

/// The top-level member `key` of `frame`, the last one written (as [`Lite::get`] answers it), read
/// exactly as [`Lite::read`] reads the frame: `None` where that read fails (the same grammar, the
/// same budget of values), `Some(None)` where the frame names no such member or is not an object.
/// Only the member is kept: no other member of the object is held.
#[must_use]
pub fn member<'a>(frame: &'a [u8], key: &str) -> Option<Option<Lite<'a>>> {
    let budget = Cell::new(MAX_LITE_NODES);
    let mut de = serde_json::Deserializer::from_slice(frame);
    let member = MemberSeed {
        budget: &budget,
        key,
    }
    .deserialize(&mut de)
    .ok()?;
    de.end().ok()?;
    Some(member)
}

/// One whole frame read under [`Lite::read`]'s budget, keeping only its top-level member `key`.
struct MemberSeed<'b, 'k> {
    budget: &'b Cell<usize>,
    key: &'k str,
}

impl<'de> DeserializeSeed<'de> for MemberSeed<'_, '_> {
    type Value = Option<Lite<'de>>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

/// Every value that is not an object is read as [`LiteVisitor`] reads it, and names no member.
macro_rules! not_an_object {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(
            fn $name<E: Error>(self, $($arg: $ty),*) -> Result<Self::Value, E> {
                LiteVisitor(self.budget).$name::<E>($($arg),*).map(|_| None)
            }
        )*
    };
}

impl<'de> Visitor<'de> for MemberSeed<'_, '_> {
    type Value = Option<Lite<'de>>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    not_an_object! {
        visit_borrowed_str(v: &'de str);
        visit_str(v: &str);
        visit_string(v: String);
        visit_bool(v: bool);
        visit_i64(v: i64);
        visit_u64(v: u64);
        visit_f64(v: f64);
        visit_unit();
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        LiteVisitor(self.budget).visit_seq(seq).map(|_| None)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        LiteVisitor(self.budget).spend::<A::Error>()?;
        let mut kept = None;
        while let Some(k) = map.next_key_seed(LiteSeed(self.budget))? {
            let Lite::Str(k) = k else {
                return Err(A::Error::custom("a member name that is not a string"));
            };
            let v = map.next_value_seed(LiteSeed(self.budget))?;
            if k == self.key {
                kept = Some(v);
            }
        }
        Ok(kept)
    }
}

/// The length [`busbar_contract::media::base64_decode`] decodes `b64` to, counted without decoding or allocating the payload.
#[must_use]
pub fn base64_len(b64: &str) -> Option<usize> {
    #[cfg(test)]
    crate::counts::bump(&crate::counts::BASE64_LENS);
    digits_len(b64, b"+/")
}

/// [`base64_len`] over either base64 alphabet, the standard one (`+`, `/`) and the URL-safe one (`-`, `_`).
#[must_use]
pub fn base64_len_any_alphabet(b64: &str) -> Option<usize> {
    digits_len(b64, b"+/-_")
}

/// The decoded length of `b64` whose non-alphanumeric digits are `extra`.
fn digits_len(b64: &str, extra: &[u8]) -> Option<usize> {
    let mut digits = 0_usize;
    let mut padded = false;
    for &b in b64.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            padded = true;
            continue;
        }
        if padded || !(b.is_ascii_alphanumeric() || extra.contains(&b)) {
            return None;
        }
        digits += 1;
    }
    (digits % 4 != 1).then_some(digits / 4 * 3 + (digits % 4).saturating_sub(1))
}
