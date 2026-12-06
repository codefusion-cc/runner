//! Every field a value of a shared type has, with its kinds, as serde sees it while the value is written: one entry a
//! path (`.` for the value itself, `.a.b` for a field of a field, `[]` for a sequence's elements, `{key}` and `{}`
//! for a map's). A field the type leaves out for its value (`skip_serializing_if`) is still named, as `skipped`, so
//! no field of the type can be missing from the list, only unfilled in the sample.

use std::fmt::Error;

use serde::Serialize;
use serde::ser::{self, Serializer};

/// A path, and its kinds in the order they were seen (`optional`, then what is in it).
pub type Field = (String, Vec<String>);

/// The fields of `value`, in the order it writes them, each once.
pub fn of<T: Serialize>(value: &T) -> Vec<Field> {
    let mut fields = Vec::new();
    value
        .serialize(Recorder {
            path: String::new(),
            fields: &mut fields,
        })
        .expect("every value can be recorded");
    fields
}

/// Adds `kind` to the kinds of `path`, once.
fn note(fields: &mut Vec<Field>, path: &str, kind: &str) {
    let path = if path.is_empty() { "." } else { path };
    let at = match fields.iter().position(|(known, _)| known == path) {
        Some(at) => at,
        None => {
            fields.push((path.to_string(), Vec::new()));
            fields.len() - 1
        }
    };
    if !fields[at].1.iter().any(|known| known == kind) {
        fields[at].1.push(kind.to_string());
    }
}

struct Recorder<'a> {
    path: String,
    fields: &'a mut Vec<Field>,
}

impl<'a> Recorder<'a> {
    fn say(self, kind: &str) -> Result<(), Error> {
        note(self.fields, &self.path, kind);
        Ok(())
    }

    /// Notes `kind` here and goes on below this path, `step` further.
    fn inner(self, kind: &str, step: &str) -> Recorder<'a> {
        note(self.fields, &self.path, kind);
        Recorder {
            path: format!("{}{step}", self.path),
            fields: self.fields,
        }
    }

    fn open(self, kind: &str, step: &str) -> Result<Compound<'a>, Error> {
        let inner = self.inner(kind, step);
        Ok(Compound {
            path: inner.path,
            fields: inner.fields,
            index: 0,
        })
    }
}

/// A sequence, tuple, map or struct being recorded: its elements go below its path.
struct Compound<'a> {
    path: String,
    fields: &'a mut Vec<Field>,
    index: usize,
}

impl Compound<'_> {
    fn element<T: Serialize + ?Sized>(&mut self, step: &str, value: &T) -> Result<(), Error> {
        value.serialize(Recorder {
            path: format!("{}{step}", self.path),
            fields: self.fields,
        })
    }

    fn next<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.index += 1;
        self.element(&format!(".{}", self.index - 1), value)
    }

    fn skipped(&mut self, key: &str) -> Result<(), Error> {
        note(self.fields, &format!("{}.{key}", self.path), "skipped");
        Ok(())
    }
}

macro_rules! primitive {
    ($($method:ident: $type:ty => $kind:literal),* $(,)?) => {
        $(fn $method(self, _: $type) -> Result<(), Error> {
            self.say($kind)
        })*
    };
}

impl<'a> Serializer for Recorder<'a> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Compound<'a>;
    type SerializeTuple = Compound<'a>;
    type SerializeTupleStruct = Compound<'a>;
    type SerializeTupleVariant = Compound<'a>;
    type SerializeMap = Compound<'a>;
    type SerializeStruct = Compound<'a>;
    type SerializeStructVariant = Compound<'a>;

    primitive! {
        serialize_bool: bool => "bool",
        serialize_i8: i8 => "i8", serialize_i16: i16 => "i16", serialize_i32: i32 => "i32",
        serialize_i64: i64 => "i64", serialize_u8: u8 => "u8", serialize_u16: u16 => "u16",
        serialize_u32: u32 => "u32", serialize_u64: u64 => "u64", serialize_f32: f32 => "f32",
        serialize_f64: f64 => "f64", serialize_char: char => "char", serialize_str: &str => "str",
        serialize_bytes: &[u8] => "bytes",
    }

    fn serialize_none(self) -> Result<(), Error> {
        self.say("none")
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), Error> {
        value.serialize(self.inner("optional", ""))
    }

    fn serialize_unit(self) -> Result<(), Error> {
        self.say("unit")
    }

    fn serialize_unit_struct(self, name: &'static str) -> Result<(), Error> {
        self.say(&format!("unit {name}"))
    }

    fn serialize_unit_variant(self, name: &'static str, _: u32, variant: &'static str) -> Result<(), Error> {
        self.say(&format!("{name}::{variant}"))
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self.inner(name, ""))
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self.inner(&format!("{name}::{variant}"), &format!("::{variant}")))
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Compound<'a>, Error> {
        self.open("seq", "")
    }

    fn serialize_tuple(self, len: usize) -> Result<Compound<'a>, Error> {
        self.open(&format!("tuple of {len}"), "")
    }

    fn serialize_tuple_struct(self, name: &'static str, len: usize) -> Result<Compound<'a>, Error> {
        self.open(&format!("{name} of {len}"), "")
    }

    fn serialize_tuple_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Compound<'a>, Error> {
        self.open(&format!("{name}::{variant} of {len}"), &format!("::{variant}"))
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Compound<'a>, Error> {
        self.open("map", "")
    }

    fn serialize_struct(self, name: &'static str, _: usize) -> Result<Compound<'a>, Error> {
        self.open(&format!("struct {name}"), "")
    }

    fn serialize_struct_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Compound<'a>, Error> {
        self.open(&format!("{name}::{variant} {{}}"), &format!("::{variant}"))
    }
}

impl ser::SerializeSeq for Compound<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.element("[]", value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeTuple for Compound<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.next(value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeTupleStruct for Compound<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.next(value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeTupleVariant for Compound<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.next(value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeMap for Compound<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Error> {
        self.element("{key}", key)
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.element("{}", value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeStruct for Compound<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), Error> {
        self.element(&format!(".{key}"), value)
    }

    fn skip_field(&mut self, key: &'static str) -> Result<(), Error> {
        self.skipped(key)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeStructVariant for Compound<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), Error> {
        self.element(&format!(".{key}"), value)
    }

    fn skip_field(&mut self, key: &'static str) -> Result<(), Error> {
        self.skipped(key)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::of;
    use serde::Serialize;

    #[derive(Serialize)]
    struct Inner {
        n: u32,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "kebab-case")]
    enum Kind {
        One,
    }

    #[derive(Serialize)]
    struct Outer {
        name: String,
        kind: Kind,
        inner: Option<Inner>,
        #[serde(skip_serializing_if = "Option::is_none")]
        later: Option<u64>,
        list: Vec<Inner>,
    }

    /// Each field is named once with its kinds, nested ones by their path, and one left out for its value is still
    /// named.
    #[test]
    fn every_field_is_named_and_one_left_out_is_named_as_skipped() {
        let value = Outer {
            name: "x".into(),
            kind: Kind::One,
            inner: Some(Inner { n: 1 }),
            later: None,
            list: vec![Inner { n: 2 }, Inner { n: 3 }],
        };
        let lines: Vec<String> = of(&value)
            .into_iter()
            .map(|(path, kinds)| format!("{path}: {}", kinds.join(" ")))
            .collect();
        assert_eq!(
            lines,
            [
                ".: struct Outer",
                ".name: str",
                ".kind: Kind::one",
                ".inner: optional struct Inner",
                ".inner.n: u32",
                ".later: skipped",
                ".list: seq",
                ".list[]: struct Inner",
                ".list[].n: u32",
            ]
        );
        assert_eq!(
            of(&Some(3u8)),
            [(".".to_string(), vec!["optional".to_string(), "u8".to_string()])]
        );
    }
}
