//! Every field a value of a shared type has, with the kind of each, as serde sees it while the value is written:
//! one line a field, `path: kind`. A field the type leaves out for its value (`skip_serializing_if`) is still named,
//! as `skipped`, so no field of the type can be missing from the list, only unfilled in the sample.

use serde::Serialize;
use serde::ser::{self, Serializer};

/// The fields of `value`, in the order it writes them, each once.
pub fn of<T: Serialize>(value: &T) -> Vec<String> {
    let mut lines = Vec::new();
    value
        .serialize(Recorder {
            path: String::new(),
            lines: &mut lines,
        })
        .expect("every value can be recorded");
    lines
}

#[derive(Debug)]
pub struct Never(String);

impl std::fmt::Display for Never {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Never {}

impl ser::Error for Never {
    fn custom<T: std::fmt::Display>(message: T) -> Self {
        Never(message.to_string())
    }
}

struct Recorder<'a> {
    path: String,
    lines: &'a mut Vec<String>,
}

impl<'a> Recorder<'a> {
    fn say(self, kind: &str) -> Result<(), Never> {
        let line = format!("{}: {kind}", if self.path.is_empty() { "." } else { &self.path });
        if !self.lines.contains(&line) {
            self.lines.push(line);
        }
        Ok(())
    }

    fn below(&mut self, step: &str) -> Recorder<'_> {
        Recorder {
            path: format!("{}{step}", self.path),
            lines: self.lines,
        }
    }

    fn open(mut self, kind: &str) -> Result<Compound<'a>, Never> {
        let line = format!("{}: {kind}", if self.path.is_empty() { "." } else { &self.path });
        if !self.lines.contains(&line) {
            self.lines.push(line);
        }
        let path = std::mem::take(&mut self.path);
        Ok(Compound {
            path,
            lines: self.lines,
            index: 0,
        })
    }
}

/// A sequence, tuple, map or struct being recorded: its elements go below its path.
struct Compound<'a> {
    path: String,
    lines: &'a mut Vec<String>,
    index: usize,
}

impl Compound<'_> {
    fn element<T: Serialize + ?Sized>(&mut self, step: String, value: &T) -> Result<(), Never> {
        value.serialize(Recorder {
            path: format!("{}{step}", self.path),
            lines: self.lines,
        })
    }

    fn skipped(&mut self, key: &str) -> Result<(), Never> {
        Recorder {
            path: format!("{}.{key}", self.path),
            lines: self.lines,
        }
        .say("skipped")
    }
}

macro_rules! primitive {
    ($($method:ident: $type:ty => $kind:literal),* $(,)?) => {
        $(fn $method(self, _: $type) -> Result<(), Never> {
            self.say($kind)
        })*
    };
}

impl<'a> Serializer for Recorder<'a> {
    type Ok = ();
    type Error = Never;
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

    fn serialize_none(self) -> Result<(), Never> {
        self.say("none")
    }

    fn serialize_some<T: Serialize + ?Sized>(mut self, value: &T) -> Result<(), Never> {
        let line = format!("{}: optional", self.path);
        if !self.lines.contains(&line) {
            self.lines.push(line);
        }
        value.serialize(self.below(""))
    }

    fn serialize_unit(self) -> Result<(), Never> {
        self.say("unit")
    }

    fn serialize_unit_struct(self, name: &'static str) -> Result<(), Never> {
        self.say(&format!("unit {name}"))
    }

    fn serialize_unit_variant(self, name: &'static str, _: u32, variant: &'static str) -> Result<(), Never> {
        self.say(&format!("{name}::{variant}"))
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        mut self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        let line = format!("{}: {name}", self.path);
        if !self.lines.contains(&line) {
            self.lines.push(line);
        }
        value.serialize(self.below(""))
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        mut self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        let line = format!("{}: {name}::{variant}", self.path);
        if !self.lines.contains(&line) {
            self.lines.push(line);
        }
        value.serialize(self.below(&format!("::{variant}")))
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Compound<'a>, Never> {
        self.open("seq")
    }

    fn serialize_tuple(self, len: usize) -> Result<Compound<'a>, Never> {
        self.open(&format!("tuple of {len}"))
    }

    fn serialize_tuple_struct(self, name: &'static str, len: usize) -> Result<Compound<'a>, Never> {
        self.open(&format!("{name} of {len}"))
    }

    fn serialize_tuple_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Compound<'a>, Never> {
        let mut compound = self.open(&format!("{name}::{variant} of {len}"))?;
        compound.path += &format!("::{variant}");
        Ok(compound)
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Compound<'a>, Never> {
        self.open("map")
    }

    fn serialize_struct(self, name: &'static str, _: usize) -> Result<Compound<'a>, Never> {
        self.open(&format!("struct {name}"))
    }

    fn serialize_struct_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Compound<'a>, Never> {
        let mut compound = self.open(&format!("{name}::{variant} {{}}"))?;
        compound.path += &format!("::{variant}");
        Ok(compound)
    }
}

impl ser::SerializeSeq for Compound<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> {
        self.element("[]".into(), value)
    }

    fn end(self) -> Result<(), Never> {
        Ok(())
    }
}

impl ser::SerializeTuple for Compound<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> {
        self.index += 1;
        self.element(format!(".{}", self.index - 1), value)
    }

    fn end(self) -> Result<(), Never> {
        Ok(())
    }
}

impl ser::SerializeTupleStruct for Compound<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> {
        ser::SerializeTuple::serialize_element(self, value)
    }

    fn end(self) -> Result<(), Never> {
        Ok(())
    }
}

impl ser::SerializeTupleVariant for Compound<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> {
        ser::SerializeTuple::serialize_element(self, value)
    }

    fn end(self) -> Result<(), Never> {
        Ok(())
    }
}

impl ser::SerializeMap for Compound<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Never> {
        self.element("{key}".into(), key)
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> {
        self.element("{}".into(), value)
    }

    fn end(self) -> Result<(), Never> {
        Ok(())
    }
}

impl ser::SerializeStruct for Compound<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), Never> {
        self.element(format!(".{key}"), value)
    }

    fn skip_field(&mut self, key: &'static str) -> Result<(), Never> {
        self.skipped(key)
    }

    fn end(self) -> Result<(), Never> {
        Ok(())
    }
}

impl ser::SerializeStructVariant for Compound<'_> {
    type Ok = ();
    type Error = Never;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), Never> {
        self.element(format!(".{key}"), value)
    }

    fn skip_field(&mut self, key: &'static str) -> Result<(), Never> {
        self.skipped(key)
    }

    fn end(self) -> Result<(), Never> {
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

    /// Each field is named with its kind, nested ones by their path, and one left out for its value is still named.
    #[test]
    fn every_field_is_named_and_one_left_out_is_named_as_skipped() {
        let value = Outer {
            name: "x".into(),
            kind: Kind::One,
            inner: Some(Inner { n: 1 }),
            later: None,
            list: vec![Inner { n: 2 }, Inner { n: 3 }],
        };
        assert_eq!(
            of(&value),
            [
                ".: struct Outer",
                ".name: str",
                ".kind: Kind::one",
                ".inner: optional",
                ".inner: struct Inner",
                ".inner.n: u32",
                ".later: skipped",
                ".list: seq",
                ".list[]: struct Inner",
                ".list[].n: u32",
            ]
        );
    }
}
