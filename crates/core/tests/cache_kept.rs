//! Disk cache kept-message invariants: `DiskCache::put` keeps both
//! languages of a `Msg` even when called inside `i18n::serialize_in`, and
//! restores the caller's serialization scope afterwards.

use manga_lens_core::cache::{DiskCache, Key};
use manga_lens_core::i18n::{self, Lang, Msg, serialize_in};
use serde::{Deserialize, Serialize};
use tempfile::tempdir;

#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Entry {
    note: Msg,
}

#[test]
fn cache_put_preserves_all_languages_and_restores_serialize_scope() {
    let dir = tempdir().unwrap();
    let cache = DiskCache::new(dir.path().to_path_buf());

    i18n::set(Lang::Vi);
    let entry = Entry {
        note: Msg::capture(|| match i18n::current() {
            Lang::Vi => "Ghi chú tiếng Việt".to_owned(),
            Lang::En => "English note".to_owned(),
        }),
    };

    // Cache write inside an answer's serialization scope keeps both languages.
    let key_c1 = Key::new(&"c1-inside-scope").unwrap();
    let stored_c1 = serialize_in(Lang::En, || cache.put(&key_c1, &entry)).unwrap();
    assert!(stored_c1, "DiskCache::put inside serialize_in must store the entry");

    let loaded_c1: Entry = cache
        .get(&key_c1)
        .unwrap()
        .expect("DiskCache::get must return the stored entry");
    assert_eq!(loaded_c1, entry, "round-tripped entry must equal original");
    assert_eq!(
        loaded_c1.note.in_lang(Lang::Vi),
        "Ghi chú tiếng Việt",
        "Vietnamese text must remain intact after put inside Lang::En scope"
    );
    assert_eq!(
        loaded_c1.note.in_lang(Lang::En),
        "English note",
        "English text must remain intact after put inside Lang::En scope"
    );

    // Control: same put outside any serialization scope also round-trips.
    let key_c2 = Key::new(&"c2-outside-scope").unwrap();
    let stored_c2 = cache.put(&key_c2, &entry).unwrap();
    assert!(stored_c2, "DiskCache::put outside any scope must store the entry");

    let loaded_c2: Entry = cache
        .get(&key_c2)
        .unwrap()
        .expect("DiskCache::get must return the control entry");
    assert_eq!(loaded_c2, entry, "control round-tripped entry must equal original");

    // After a scoped write, serialize_in(Lang::Vi, ...) still serializes Msg as a plain Vietnamese string.
    let json = serialize_in(Lang::Vi, || serde_json::to_string(&entry)).unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        value["note"],
        serde_json::Value::String("Ghi chú tiếng Việt".to_owned()),
        "serialize_in(Lang::Vi, ...) after cache write must still emit the plain Vietnamese string"
    );
}
