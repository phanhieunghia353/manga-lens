//! The language of the messages a person reads: the app window, `Uninstall.exe`
//! and the errors the extension API returns. Every text lives in the catalog
//! ([`crate::text`], one file per language, an exhaustive `match` each), so a
//! message cannot exist in one language only. Prompts sent to the translation
//! model are not messages and never go through here.
//!
//! The choice is process-wide ([`set`]): the app sets it from Ngôn ngữ giao
//! diện at start and whenever it changes ([`crate::preferences`]). One thread
//! can render in another language for a moment ([`render_in`]): a kept message
//! ([`Msg`]) is rendered in every language when it is made, and the app's log
//! line in English.

use std::cell::Cell;
use std::sync::atomic::{AtomicU8, Ordering};

/// A language messages can be shown in. Adding one: a variant here, in
/// [`Lang::ALL`], and one catalog file in [`crate::text`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Lang {
    /// Tiếng Việt, the source language.
    #[default]
    Vi,
    /// English, also the language of the app's log.
    En,
}

impl Lang {
    /// Every language, in a fixed order ([`Msg`] keeps one text per entry).
    pub const ALL: [Self; 2] = [Self::Vi, Self::En];
    /// Number of languages.
    pub const COUNT: usize = Self::ALL.len();

    const fn index(self) -> usize {
        match self {
            Self::Vi => 0,
            Self::En => 1,
        }
    }

    const fn code(self) -> u8 {
        match self {
            Self::Vi => 0,
            Self::En => 1,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::En,
            _ => Self::Vi,
        }
    }

    /// The language's tag on the wire and in the cache (`vi`, `en`).
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Vi => "vi",
            Self::En => "en",
        }
    }

    /// The language with this exact tag (`vi`, `en`); anything else is none.
    #[must_use]
    pub fn from_tag(tag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|lang| lang.tag() == tag)
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

thread_local! {
    /// A language that this thread renders in for a moment ([`render_in`]).
    static OVERRIDE: Cell<Option<Lang>> = const { Cell::new(None) };
    /// While an answer to the extension is serialized ([`serialize_in`]): the
    /// language a [`Msg`] is written in. Otherwise a `Msg` is written with
    /// every language (the disk cache form).
    static WIRE: Cell<Option<Lang>> = const { Cell::new(None) };
}

/// Shows messages in `lang` from now on, in every thread.
pub fn set(lang: Lang) {
    CURRENT.store(lang.code(), Ordering::Relaxed);
}

/// The language messages render in on this thread: the one [`render_in`] set
/// for the moment, else the process-wide one ([`set`]).
#[must_use]
pub fn current() -> Lang {
    OVERRIDE.with(Cell::get).unwrap_or_else(|| Lang::from_code(CURRENT.load(Ordering::Relaxed)))
}

/// Runs `f` with every message on this thread rendered in `lang` (the catalog
/// and every `Display` built from it), then restores what was there,
/// also when `f` panics. Other threads are not affected.
pub fn render_in<R>(lang: Lang, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Lang>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(OVERRIDE.with(|cell| cell.replace(Some(lang))));
    f()
}

/// Runs `f` (the serialization of an answer to the extension) with every
/// [`Msg`] it serializes written as its text in `lang`, then restores what was
/// there, also when `f` panics. Serialization is synchronous, so the scope
/// never spans an `.await`.
pub fn serialize_in<R>(lang: Lang, f: impl FnOnce() -> R) -> R {
    with_wire(Some(lang), f)
}

/// Runs `f` (a write that keeps data, such as the cache) with every [`Msg`]
/// written in every language, even when called inside [`serialize_in`]; then
/// restores what was there, also when `f` panics.
pub fn serialize_kept<R>(f: impl FnOnce() -> R) -> R {
    with_wire(None, f)
}

fn with_wire<R>(wire: Option<Lang>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Lang>);
    impl Drop for Restore {
        fn drop(&mut self) {
            WIRE.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(WIRE.with(|cell| cell.replace(wire)));
    f()
}

/// A message kept as data: its text in every language, so it can be drawn
/// again in whatever language is chosen later, and logged in English.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Msg([String; Lang::COUNT]);

impl Msg {
    /// Renders `text` once per language ([`render_in`]): `text` may build the
    /// message through any `Display` chain that uses the catalog.
    pub fn capture(text: impl Fn() -> String) -> Self {
        Self(Lang::ALL.map(|lang| render_in(lang, &text)))
    }

    /// A catalog text in every language.
    #[must_use]
    pub fn text(text: &crate::text::Text) -> Self {
        Self(Lang::ALL.map(|lang| crate::text::render(lang, text)))
    }

    /// No message.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Whether there is no message.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(String::is_empty)
    }

    /// The text in the current language of this thread ([`current`]).
    #[must_use]
    pub fn get(&self) -> &str {
        self.in_lang(current())
    }

    /// The text in `lang`.
    #[must_use]
    pub fn in_lang(&self, lang: Lang) -> &str {
        self.0.get(lang.index()).map_or("", String::as_str)
    }

    /// The English text (the app's log is English).
    #[must_use]
    pub fn en(&self) -> &str {
        self.in_lang(Lang::En)
    }
}

/// The text in the current language of this thread (as [`Msg::get`]).
impl std::fmt::Display for Msg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.get())
    }
}

/// Inside [`serialize_in`]: the text in that language (what the extension
/// reads). Elsewhere: an object with one text per language tag, which is how
/// the disk cache keeps it.
impl serde::Serialize for Msg {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        if let Some(lang) = WIRE.with(Cell::get) {
            return serializer.serialize_str(self.in_lang(lang));
        }
        let mut map = serializer.serialize_map(Some(Lang::COUNT))?;
        for lang in Lang::ALL {
            map.serialize_entry(lang.tag(), self.in_lang(lang))?;
        }
        map.end()
    }
}

/// Only the cache form: an object with exactly one string per language tag.
/// A missing, repeated or unknown language, or a plain string, is refused.
impl<'de> serde::Deserialize<'de> for Msg {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Texts;
        impl<'de> serde::de::Visitor<'de> for Texts {
            type Value = Msg;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object with one text per language")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Msg, A::Error> {
                let mut texts: [Option<String>; Lang::COUNT] = Default::default();
                while let Some(tag) = map.next_key::<String>()? {
                    let Some(lang) = Lang::from_tag(&tag) else {
                        return Err(serde::de::Error::custom(format!("unknown language {tag:?}")));
                    };
                    let slot = texts.get_mut(lang.index()).ok_or_else(|| serde::de::Error::custom("language out of range"))?;
                    if slot.replace(map.next_value::<String>()?).is_some() {
                        return Err(serde::de::Error::custom(format!("language {tag:?} given twice")));
                    }
                }
                let mut out: [String; Lang::COUNT] = Default::default();
                for lang in Lang::ALL {
                    let (Some(slot), Some(text)) = (out.get_mut(lang.index()), texts.get_mut(lang.index()).and_then(Option::take)) else {
                        return Err(serde::de::Error::custom(format!("language {:?} missing", lang.tag())));
                    };
                    *slot = text;
                }
                Ok(Msg(out))
            }
        }
        deserializer.deserialize_map(Texts)
    }
}

/// Whether messages render in English on this thread.
fn english() -> bool {
    current() == Lang::En
}

/// `1,5` in Vietnamese, `1.5` in English.
#[must_use]
pub fn decimal_separator() -> char {
    if english() { '.' } else { ',' }
}
