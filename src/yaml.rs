// SPDX-License-Identifier: LGPL-2.1-or-later AND MIT
//
// The emitter and the resolver patterns are derived from PyYAML, rewritten in Rust for reel in
// 2026. PyYAML comes under this license:
//
// Copyright (c) 2017-2021 Ingy döt Net
// Copyright (c) 2006-2016 Kirill Simonov
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of
// this software and associated documentation files (the "Software"), to deal in
// the Software without restriction, including without limitation the rights to
// use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies
// of the Software, and to permit persons to whom the Software is furnished to do
// so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! YAML the way PyYAML reads and writes it: `safe_load` and
//! `safe_dump(sort_keys=False, allow_unicode=True)`.
//!
//! Parsing is left to `yaml-rust2`, but it resolves plain scalars by YAML 1.2, where `yes` is a
//! string and `2026-12-22` nothing special. PyYAML resolves by YAML 1.1, so both directions here
//! use PyYAML's own resolver patterns. The emitter is a port of the part of PyYAML's emitter that
//! block style ever reaches; no crate writes byte-identical output.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use yaml_rust2::parser::{Event, MarkedEventReceiver, Parser};
use yaml_rust2::scanner::{Marker, TScalarStyle};

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    /// A plain scalar PyYAML reads as something other than a string or a number we hold: a
    /// timestamp, or an integer beyond `i64`. Kept as written and written back the same way.
    Raw(String),
    Seq(Vec<Value>),
    /// Pairs in file order; a later duplicate key replaces the earlier value, as in PyYAML.
    Map(Vec<(Value, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Map(pairs) => pairs
                .iter()
                .find(|(found, _)| matches!(found, Value::Str(name) if name == key))
                .map(|(_, value)| value),
            _ => None,
        }
    }

    /// Python's `dict[key] = value`: replaced where the key stands, appended where it is new.
    /// A value that is no mapping is left as it is.
    pub fn set(&mut self, key: &str, value: Value) {
        let Value::Map(pairs) = self else { return };
        match pairs
            .iter_mut()
            .find(|(found, _)| matches!(found, Value::Str(name) if name == key))
        {
            Some((_, slot)) => *slot = value,
            None => pairs.push((Value::Str(key.to_string()), value)),
        }
    }

    /// Python's `dict.pop(key, None)`. A value that is no mapping is left as it is.
    pub fn remove(&mut self, key: &str) {
        if let Value::Map(pairs) = self {
            pairs.retain(|(found, _)| !matches!(found, Value::Str(name) if name == key));
        }
    }

    /// Python's truthiness, which is what `if not entry` asks.
    pub fn is_truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(value) => *value,
            Value::Int(value) => *value != 0,
            Value::Float(value) => *value != 0.0,
            Value::Str(text) => !text.is_empty(),
            Value::Raw(_) => true,
            Value::Seq(items) => !items.is_empty(),
            Value::Map(pairs) => !pairs.is_empty(),
        }
    }

    /// Python's `repr`, for messages that quote a value back to a person.
    pub fn repr(&self) -> String {
        match self {
            Value::Null => "None".to_string(),
            Value::Bool(true) => "True".to_string(),
            Value::Bool(false) => "False".to_string(),
            Value::Int(value) => value.to_string(),
            Value::Float(value) => python_float_repr(*value),
            // shortcut: Python switches to double quotes when the text holds a single one; only
            // a person reads this.
            Value::Str(text) => format!("'{text}'"),
            Value::Raw(text) => text.clone(),
            Value::Seq(items) => {
                let shown: Vec<String> = items.iter().map(Value::repr).collect();
                format!("[{}]", shown.join(", "))
            }
            Value::Map(pairs) => {
                let shown: Vec<String> = pairs
                    .iter()
                    .map(|(key, value)| format!("{}: {}", key.repr(), value.repr()))
                    .collect();
                format!("{{{}}}", shown.join(", "))
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Str,
    Null,
    Bool,
    Int,
    Float,
    Timestamp,
    /// `<<` and `=`: a plain scalar PyYAML would not read back as a string.
    Special,
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("resolver pattern compiles")
}

// Copied from PyYAML's `resolver.py`, which decides which plain scalars are not strings.
static RESOLVERS: LazyLock<Vec<(Kind, Regex)>> = LazyLock::new(|| {
    vec![
        (
            Kind::Bool,
            pattern(
                r"(?x)^(?:yes|Yes|YES|no|No|NO
                |true|True|TRUE|false|False|FALSE
                |on|On|ON|off|Off|OFF)$",
            ),
        ),
        (
            Kind::Float,
            pattern(
                r"(?x)^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?
                |\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?
                |[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*
                |[-+]?\.(?:inf|Inf|INF)
                |\.(?:nan|NaN|NAN))$",
            ),
        ),
        (
            Kind::Int,
            pattern(
                r"(?x)^(?:[-+]?0b[0-1_]+
                |[-+]?0[0-7_]+
                |[-+]?(?:0|[1-9][0-9_]*)
                |[-+]?0x[0-9a-fA-F_]+
                |[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$",
            ),
        ),
        (Kind::Special, pattern(r"^(?:<<)$")),
        (Kind::Null, pattern(r"^(?:~|null|Null|NULL|)$")),
        (
            Kind::Timestamp,
            pattern(
                r"(?x)^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]
                |[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?
                (?:[Tt]|[\ \t]+)[0-9][0-9]?
                :[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?
                (?:[\ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$",
            ),
        ),
        (Kind::Special, pattern(r"^(?:=)$")),
    ]
});

fn resolve(plain: &str) -> Kind {
    RESOLVERS
        .iter()
        .find(|(_, pattern)| pattern.is_match(plain))
        .map_or(Kind::Str, |(kind, _)| *kind)
}

fn sign_and_digits(text: &str) -> (i64, String) {
    let cleaned = text.replace('_', "");
    match cleaned.strip_prefix('-') {
        Some(rest) => (-1, rest.to_string()),
        None => (1, cleaned.trim_start_matches('+').to_string()),
    }
}

fn sexagesimal<T: std::ops::Add<Output = T> + std::ops::Mul<Output = T> + From<u8> + Copy>(
    mut parts: impl Iterator<Item = Option<T>>,
) -> Option<T> {
    parts.try_fold(T::from(0), |total, part| Some(total * T::from(60) + part?))
}

fn construct_int(text: &str) -> Option<i64> {
    let (sign, digits) = sign_and_digits(text);
    let magnitude = if let Some(binary) = digits.strip_prefix("0b") {
        i64::from_str_radix(binary, 2).ok()?
    } else if let Some(hex) = digits.strip_prefix("0x") {
        i64::from_str_radix(hex, 16).ok()?
    } else if digits.len() > 1 && digits.starts_with('0') {
        i64::from_str_radix(&digits, 8).ok()?
    } else if digits.contains(':') {
        sexagesimal(digits.split(':').map(|part| part.parse::<i64>().ok()))?
    } else {
        digits.parse().ok()?
    };
    magnitude.checked_mul(sign)
}

fn construct_float(text: &str) -> f64 {
    let (sign, digits) = sign_and_digits(&text.to_lowercase());
    let magnitude = match digits.as_str() {
        ".inf" => f64::INFINITY,
        ".nan" => return f64::NAN,
        _ if digits.contains(':') => {
            sexagesimal(digits.split(':').map(|part| part.parse::<f64>().ok())).unwrap_or(f64::NAN)
        }
        _ => digits.parse().unwrap_or(f64::NAN),
    };
    sign as f64 * magnitude
}

fn construct_plain(text: String) -> Value {
    match resolve(&text) {
        Kind::Null => Value::Null,
        Kind::Bool => Value::Bool(matches!(
            text.to_lowercase().as_str(),
            "yes" | "true" | "on"
        )),
        Kind::Int => construct_int(&text).map_or(Value::Raw(text), Value::Int),
        Kind::Float => Value::Float(construct_float(&text)),
        Kind::Timestamp => Value::Raw(text),
        // shortcut: a merge key `<<` is kept as a plain key instead of being merged in; no
        // sidecar has carried one.
        Kind::Str | Kind::Special => Value::Str(text),
    }
}

enum Frame {
    Seq(Vec<Value>, usize),
    Map(Vec<(Value, Value)>, Option<Value>, usize),
}

#[derive(Default)]
struct Loader {
    stack: Vec<Frame>,
    anchors: HashMap<usize, Value>,
    documents: Vec<Value>,
    error: Option<String>,
}

impl Loader {
    fn finish(&mut self, value: Value, anchor: usize) {
        if anchor > 0 {
            self.anchors.insert(anchor, value.clone());
        }
        match self.stack.last_mut() {
            None => self.documents.push(value),
            Some(Frame::Seq(items, _)) => items.push(value),
            Some(Frame::Map(_, pending @ None, _)) => {
                if matches!(value, Value::Seq(_) | Value::Map(_)) {
                    self.error = Some("found unhashable key".to_string());
                }
                *pending = Some(value);
            }
            Some(Frame::Map(pairs, pending, _)) => {
                let key = pending.take().expect("a key is pending");
                match pairs.iter_mut().find(|(found, _)| *found == key) {
                    Some(pair) => pair.1 = value,
                    None => pairs.push((key, value)),
                }
            }
        }
    }
}

impl MarkedEventReceiver for Loader {
    fn on_event(&mut self, event: Event, _mark: Marker) {
        match event {
            Event::Scalar(text, style, anchor, tag) => {
                let is_str = style != TScalarStyle::Plain
                    || tag.is_some_and(|tag| tag.suffix == "str" || tag.suffix.ends_with(":str"));
                let value = if is_str {
                    Value::Str(text)
                } else {
                    construct_plain(text)
                };
                self.finish(value, anchor);
            }
            Event::SequenceStart(anchor, _) => self.stack.push(Frame::Seq(Vec::new(), anchor)),
            Event::MappingStart(anchor, _) => {
                self.stack.push(Frame::Map(Vec::new(), None, anchor));
            }
            Event::SequenceEnd | Event::MappingEnd => match self.stack.pop() {
                Some(Frame::Seq(items, anchor)) => self.finish(Value::Seq(items), anchor),
                Some(Frame::Map(pairs, _, anchor)) => self.finish(Value::Map(pairs), anchor),
                None => {}
            },
            Event::Alias(id) => {
                let value = self.anchors.get(&id).cloned().unwrap_or(Value::Null);
                self.finish(value, 0);
            }
            _ => {}
        }
    }
}

/// Reads one YAML document the way PyYAML `safe_load` does; an empty stream is `Null`.
pub fn load(text: &str) -> Result<Value, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut loader = Loader::default();
    Parser::new_from_str(text)
        .load(&mut loader, true)
        .map_err(|error| error.to_string())?;
    if let Some(error) = loader.error {
        return Err(error);
    }
    let mut documents = loader.documents.into_iter();
    match (documents.next(), documents.next()) {
        (None, _) => Ok(Value::Null),
        (Some(document), None) => Ok(document),
        (Some(_), Some(_)) => Err("expected a single document in the stream".to_string()),
    }
}

/// Writes a value exactly as PyYAML `safe_dump(value, sort_keys=False, allow_unicode=True)`.
pub fn dump(value: &Value) -> String {
    let mut emitter = Emitter {
        out: String::new(),
        column: 0,
        whitespace: true,
        indention: true,
        indent: None,
        indents: Vec::new(),
    };
    emitter.node(value, false, false);
    emitter.indent = None;
    emitter.write_indent();
    emitter.out
}

/// Python's `repr` of a float: shortest round-trip digits, exponent below 1e-4 and from 1e16 on.
fn python_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("{:e} has an exponent");
    let exponent: i32 = exponent.parse().expect("exponent is a number");
    if value != 0.0 && !(-4..16).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{mantissa}e{sign}{:02}", exponent.abs());
    }
    let fixed = format!("{value}");
    if fixed.contains('.') {
        fixed
    } else {
        format!("{fixed}.0")
    }
}

fn yaml_float(value: f64) -> String {
    if value.is_nan() {
        return ".nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { ".inf" } else { "-.inf" }.to_string();
    }
    let text = python_float_repr(value).to_lowercase();
    if !text.contains('.') && text.contains('e') {
        text.replacen('e', ".0e", 1)
    } else {
        text
    }
}

fn is_break(ch: char) -> bool {
    matches!(ch, '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn is_blank_or_end(ch: char) -> bool {
    matches!(ch, '\0' | ' ' | '\t' | '\r') || is_break(ch)
}

struct Analysis {
    empty: bool,
    multiline: bool,
    allow_block_plain: bool,
    allow_single_quoted: bool,
}

fn analyze(scalar: &[char]) -> Analysis {
    if scalar.is_empty() {
        return Analysis {
            empty: true,
            multiline: false,
            allow_block_plain: true,
            allow_single_quoted: true,
        };
    }
    let mut block_indicators = false;
    let mut line_breaks = false;
    let mut special_characters = false;
    let mut leading_space = false;
    let mut leading_break = false;
    let mut trailing_space = false;
    let mut trailing_break = false;
    let mut break_space = false;
    let mut space_break = false;

    let text: String = scalar.iter().collect();
    if text.starts_with("---") || text.starts_with("...") {
        block_indicators = true;
    }
    let mut preceded_by_whitespace = true;
    let mut followed_by_whitespace = scalar.len() == 1 || is_blank_or_end(scalar[1]);
    let mut previous_space = false;
    let mut previous_break = false;
    let last = scalar.len() - 1;

    for (index, &ch) in scalar.iter().enumerate() {
        if index == 0 {
            if "#,[]{}&*!|>'\"%@`".contains(ch) {
                block_indicators = true;
            }
            if (ch == '?' || ch == ':' || ch == '-') && followed_by_whitespace {
                block_indicators = true;
            }
        } else if (ch == ':' && followed_by_whitespace) || (ch == '#' && preceded_by_whitespace) {
            block_indicators = true;
        }

        if is_break(ch) {
            line_breaks = true;
        }
        if !(ch == '\n' || (' '..='~').contains(&ch)) {
            let printable = (ch == '\u{85}'
                || ('\u{A0}'..='\u{D7FF}').contains(&ch)
                || ('\u{E000}'..='\u{FFFD}').contains(&ch)
                || ('\u{10000}'..'\u{10FFFF}').contains(&ch))
                && ch != '\u{FEFF}';
            if !printable {
                special_characters = true;
            }
        }

        if ch == ' ' {
            leading_space |= index == 0;
            trailing_space |= index == last;
            break_space |= previous_break;
            previous_space = true;
            previous_break = false;
        } else if is_break(ch) {
            leading_break |= index == 0;
            trailing_break |= index == last;
            space_break |= previous_space;
            previous_space = false;
            previous_break = true;
        } else {
            previous_space = false;
            previous_break = false;
        }

        preceded_by_whitespace = is_blank_or_end(ch);
        followed_by_whitespace = index + 2 >= scalar.len() || is_blank_or_end(scalar[index + 2]);
    }

    let mut allow_block_plain =
        !(leading_space || leading_break || trailing_space || trailing_break);
    let mut allow_single_quoted = true;
    if break_space {
        allow_block_plain = false;
        allow_single_quoted = false;
    }
    if space_break || special_characters {
        allow_block_plain = false;
        allow_single_quoted = false;
    }
    if line_breaks || block_indicators {
        allow_block_plain = false;
    }
    Analysis {
        empty: false,
        multiline: line_breaks,
        allow_block_plain,
        allow_single_quoted,
    }
}

struct Emitter {
    out: String,
    column: usize,
    whitespace: bool,
    indention: bool,
    indent: Option<usize>,
    indents: Vec<Option<usize>>,
}

const BEST_WIDTH: usize = 80;
const BEST_INDENT: usize = 2;

impl Emitter {
    fn node(&mut self, value: &Value, mapping: bool, simple_key: bool) {
        match value {
            Value::Seq(items) if items.is_empty() => self.empty_collection('[', ']'),
            Value::Map(pairs) if pairs.is_empty() => self.empty_collection('{', '}'),
            Value::Seq(items) => self.block_sequence(items, mapping),
            Value::Map(pairs) => self.block_mapping(pairs),
            Value::Str(text) => {
                let plain = resolve(text) == Kind::Str;
                self.scalar(text, plain, simple_key);
            }
            Value::Null => self.scalar("null", true, simple_key),
            Value::Bool(value) => {
                self.scalar(if *value { "true" } else { "false" }, true, simple_key)
            }
            Value::Int(value) => self.scalar(&value.to_string(), true, simple_key),
            Value::Float(value) => self.scalar(&yaml_float(*value), true, simple_key),
            Value::Raw(text) => self.scalar(text, true, simple_key),
        }
    }

    fn increase_indent(&mut self, flow: bool, indentless: bool) {
        self.indents.push(self.indent);
        self.indent = match self.indent {
            None if flow => Some(BEST_INDENT),
            None => Some(0),
            Some(indent) if !indentless => Some(indent + BEST_INDENT),
            Some(indent) => Some(indent),
        };
    }

    fn decrease_indent(&mut self) {
        self.indent = self.indents.pop().expect("indents are balanced");
    }

    fn empty_collection(&mut self, open: char, close: char) {
        self.write_indicator(&open.to_string(), true, true, false);
        self.increase_indent(true, false);
        self.decrease_indent();
        self.write_indicator(&close.to_string(), false, false, false);
    }

    fn block_sequence(&mut self, items: &[Value], mapping: bool) {
        let indentless = mapping && !self.indention;
        self.increase_indent(false, indentless);
        for item in items {
            self.write_indent();
            self.write_indicator("-", true, false, true);
            self.node(item, false, false);
        }
        self.decrease_indent();
    }

    fn block_mapping(&mut self, pairs: &[(Value, Value)]) {
        self.increase_indent(false, false);
        for (key, value) in pairs {
            self.write_indent();
            if is_simple_key(key) {
                self.node(key, true, true);
                self.write_indicator(":", false, false, false);
            } else {
                self.write_indicator("?", true, false, true);
                self.node(key, true, false);
                self.write_indent();
                self.write_indicator(":", true, false, true);
            }
            self.node(value, true, false);
        }
        self.decrease_indent();
    }

    fn scalar(&mut self, text: &str, implicit_plain: bool, simple_key: bool) {
        self.increase_indent(true, false);
        let chars: Vec<char> = text.chars().collect();
        let analysis = analyze(&chars);
        let split = !simple_key;
        if implicit_plain
            && !(simple_key && (analysis.empty || analysis.multiline))
            && analysis.allow_block_plain
        {
            self.write_plain(&chars, split);
        } else if analysis.allow_single_quoted && !(simple_key && analysis.multiline) {
            self.write_single_quoted(&chars, split);
        } else {
            self.write_double_quoted(&chars, split);
        }
        self.decrease_indent();
    }

    fn write(&mut self, data: &str) {
        self.column += data.chars().count();
        self.out.push_str(data);
    }

    fn write_chars(&mut self, data: &[char]) {
        self.column += data.len();
        self.out.extend(data);
    }

    fn write_indicator(
        &mut self,
        indicator: &str,
        need_whitespace: bool,
        whitespace: bool,
        indention: bool,
    ) {
        if !self.whitespace && need_whitespace {
            self.write(" ");
        }
        self.write(indicator);
        self.whitespace = whitespace;
        self.indention = self.indention && indention;
    }

    fn write_indent(&mut self) {
        let indent = self.indent.unwrap_or(0);
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            self.write_line_break(None);
        }
        if self.column < indent {
            self.whitespace = true;
            self.write(&" ".repeat(indent - self.column));
        }
    }

    fn write_line_break(&mut self, data: Option<char>) {
        self.out.push(data.unwrap_or('\n'));
        self.whitespace = true;
        self.indention = true;
        self.column = 0;
    }

    fn write_breaks(&mut self, breaks: &[char]) {
        if breaks[0] == '\n' {
            self.write_line_break(None);
        }
        for &br in breaks {
            self.write_line_break(Some(br));
        }
        self.write_indent();
    }

    fn write_plain(&mut self, text: &[char], split: bool) {
        if text.is_empty() {
            return;
        }
        if !self.whitespace {
            self.write(" ");
        }
        self.whitespace = false;
        self.indention = false;
        let mut spaces = false;
        let mut breaks = false;
        let mut start = 0;
        for end in 0..=text.len() {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end && self.column > BEST_WIDTH && split {
                        self.write_indent();
                        self.whitespace = false;
                        self.indention = false;
                    } else {
                        self.write_chars(&text[start..end]);
                    }
                    start = end;
                }
            } else if breaks {
                if !ch.is_some_and(is_break) {
                    self.write_breaks(&text[start..end]);
                    self.whitespace = false;
                    self.indention = false;
                    start = end;
                }
            } else if ch.is_none_or(|ch| ch == ' ' || is_break(ch)) {
                self.write_chars(&text[start..end]);
                start = end;
            }
            if let Some(ch) = ch {
                spaces = ch == ' ';
                breaks = is_break(ch);
            }
        }
    }

    fn write_single_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("'", true, false, false);
        let mut spaces = false;
        let mut breaks = false;
        let mut start = 0;
        for end in 0..=text.len() {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end
                        && self.column > BEST_WIDTH
                        && split
                        && start != 0
                        && end != text.len()
                    {
                        self.write_indent();
                    } else {
                        self.write_chars(&text[start..end]);
                    }
                    start = end;
                }
            } else if breaks {
                if !ch.is_some_and(is_break) {
                    self.write_breaks(&text[start..end]);
                    start = end;
                }
            } else if ch.is_none_or(|ch| ch == ' ' || ch == '\'' || is_break(ch)) && start < end {
                self.write_chars(&text[start..end]);
                start = end;
            }
            if ch == Some('\'') {
                self.write("''");
                start = end + 1;
            }
            if let Some(ch) = ch {
                spaces = ch == ' ';
                breaks = is_break(ch);
            }
        }
        self.write_indicator("'", false, false, false);
    }

    fn write_double_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("\"", true, false, false);
        let mut start = 0;
        for end in 0..=text.len() {
            let ch = text.get(end).copied();
            let escaped = ch.is_none_or(|ch| {
                "\"\\\u{85}\u{2028}\u{2029}\u{FEFF}".contains(ch)
                    || !((' '..='~').contains(&ch)
                        || ('\u{A0}'..='\u{D7FF}').contains(&ch)
                        || ('\u{E000}'..='\u{FFFD}').contains(&ch))
            });
            if escaped {
                if start < end {
                    self.write_chars(&text[start..end]);
                    start = end;
                }
                if let Some(ch) = ch {
                    self.write(&escape(ch));
                    start = end + 1;
                }
            }
            if 0 < end
                && end + 1 < text.len()
                && (ch == Some(' ') || start >= end)
                && (self.column + end) as isize - start as isize > BEST_WIDTH as isize
                && split
            {
                let mut data: String = text[start.min(end)..end].iter().collect();
                data.push('\\');
                if start < end {
                    start = end;
                }
                self.write(&data);
                self.write_indent();
                self.whitespace = false;
                self.indention = false;
                if text[start] == ' ' {
                    self.write("\\");
                }
            }
        }
        self.write_indicator("\"", false, false, false);
    }
}

fn escape(ch: char) -> String {
    let short = match ch {
        '\0' => '0',
        '\x07' => 'a',
        '\x08' => 'b',
        '\t' => 't',
        '\n' => 'n',
        '\x0B' => 'v',
        '\x0C' => 'f',
        '\r' => 'r',
        '\x1B' => 'e',
        '"' => '"',
        '\\' => '\\',
        '\u{85}' => 'N',
        '\u{A0}' => '_',
        '\u{2028}' => 'L',
        '\u{2029}' => 'P',
        _ => {
            let code = ch as u32;
            return if code <= 0xFF {
                format!("\\x{code:02X}")
            } else if code <= 0xFFFF {
                format!("\\u{code:04X}")
            } else {
                format!("\\U{code:08X}")
            };
        }
    };
    format!("\\{short}")
}

fn is_simple_key(key: &Value) -> bool {
    match key {
        Value::Seq(items) => items.is_empty(),
        Value::Map(pairs) => pairs.is_empty(),
        Value::Str(text) | Value::Raw(text) => {
            let chars: Vec<char> = text.chars().collect();
            let analysis = analyze(&chars);
            chars.len() < 128 && !analysis.empty && !analysis.multiline
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERYTHING: &str = include_str!("../tests/data/sidecars/everything.yaml");

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(key, value)| (Value::Str(key.to_string()), value.clone()))
                .collect(),
        )
    }

    #[test]
    fn what_pyyaml_wrote_comes_back_byte_for_byte() {
        let value = load(EVERYTHING).expect("fixture loads");

        assert_eq!(dump(&value), EVERYTHING);
    }

    #[test]
    fn a_next_line_character_is_a_line_break_in_single_quotes() {
        // What PyYAML writes for it; read back, YAML 1.2 no longer counts it as a break.
        let value = Value::Seq(vec![Value::Str("\u{85}next".into())]);

        assert_eq!(dump(&value), "- '\u{85}  next'\n");
    }

    #[test]
    fn plain_scalars_are_read_by_yaml_1_1_like_pyyaml() {
        let value = load(
            "a: yes\nb: Off\nc: ~\nd: 0x1F\ne: 017\nf: 1_000\ng: 1:30\nh: 1.5e+3\ni: -.inf\n\
             j: 2026-12-22\nk: '123'\nl: !!str 5\nm: 1e3\nn: 99999999999999999999\no: 0b101\n",
        )
        .unwrap();

        assert_eq!(value.get("a"), Some(&Value::Bool(true)));
        assert_eq!(value.get("b"), Some(&Value::Bool(false)));
        assert_eq!(value.get("c"), Some(&Value::Null));
        assert_eq!(value.get("d"), Some(&Value::Int(31)));
        assert_eq!(value.get("e"), Some(&Value::Int(15)));
        assert_eq!(value.get("f"), Some(&Value::Int(1000)));
        assert_eq!(value.get("g"), Some(&Value::Int(90)));
        assert_eq!(value.get("h"), Some(&Value::Float(1500.0)));
        assert_eq!(value.get("i"), Some(&Value::Float(f64::NEG_INFINITY)));
        assert_eq!(value.get("j"), Some(&Value::Raw("2026-12-22".into())));
        assert_eq!(value.get("k"), Some(&Value::Str("123".into())));
        assert_eq!(value.get("l"), Some(&Value::Str("5".into())));
        assert_eq!(value.get("m"), Some(&Value::Str("1e3".into())));
        assert_eq!(
            value.get("n"),
            Some(&Value::Raw("99999999999999999999".into()))
        );
        assert_eq!(value.get("o"), Some(&Value::Int(5)));
    }

    #[test]
    fn a_later_duplicate_key_replaces_the_value_in_place() {
        let value = load("a: 1\nb: 2\na: 3\n").unwrap();

        assert_eq!(value, map(&[("a", Value::Int(3)), ("b", Value::Int(2))]));
    }

    #[test]
    fn an_alias_repeats_its_anchor() {
        let value = load("a: &x [1]\nb: *x\n").unwrap();

        assert_eq!(value.get("b"), Some(&Value::Seq(vec![Value::Int(1)])));
    }

    #[test]
    fn an_empty_stream_is_null() {
        assert_eq!(load(""), Ok(Value::Null));
    }

    #[test]
    fn a_byte_order_mark_is_skipped() {
        assert_eq!(
            load("\u{feff}schema: 1\n"),
            Ok(map(&[("schema", Value::Int(1))]))
        );
    }

    #[test]
    fn two_documents_are_refused() {
        assert!(load("a: 1\n---\nb: 2\n").is_err());
    }

    #[test]
    fn a_list_as_key_is_refused() {
        assert!(load("? [1]\n: x\n").is_err());
    }

    #[test]
    fn bad_syntax_is_refused() {
        assert!(load("a: [1\n").is_err());
    }

    #[test]
    fn a_key_too_long_for_a_simple_key_is_written_as_a_complex_one() {
        let key = "k".repeat(128);
        let value = Value::Map(vec![(Value::Str(key.clone()), Value::Int(1))]);

        assert_eq!(dump(&value), format!("? {key}\n: 1\n"));
    }

    #[test]
    fn floats_are_written_like_python_repr() {
        assert_eq!(yaml_float(1e16), "1.0e+16");
        assert_eq!(yaml_float(1e15), "1000000000000000.0");
        assert_eq!(yaml_float(0.0001), "0.0001");
        assert_eq!(yaml_float(0.00001), "1.0e-05");
        assert_eq!(yaml_float(-0.0), "-0.0");
        assert_eq!(yaml_float(2.5e-300), "2.5e-300");
    }
}
