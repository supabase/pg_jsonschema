/// Backend-local LRU caches mapping schemas to compiled validators, one per instance
/// representation.
///
/// PostgreSQL backends are single-threaded OS processes, so a `thread_local`
/// `RefCell` is sufficient — no mutex needed.
use std::cell::RefCell;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::thread::LocalKey;

use jsonschema::{
    Validator,
    json::{Json, Jsonb, SerdeJson},
};

const CAPACITY: NonZeroUsize = NonZeroUsize::new(128).expect("128 is non zero");

/// Bounds the total text of the schemas in [`Cache::json`], not their memory: a validator takes 5
/// to 15 times its text, and a single `pattern` can take megabytes.
const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct Cache<F: Json> {
    /// Schemas of type `jsonschema`, by canonical text.
    canonical: lru::LruCache<String, Arc<Validator<F>>>,
    /// Schemas passed as `json`, by their own text: an error message quotes the schema as it was
    /// written, and `1.0` and `1` are the same canonical text. `None` is a schema seen once.
    json: lru::LruCache<Vec<u8>, Option<Arc<Validator<F>>>>,
}

impl<F: Json> Cache<F> {
    fn new() -> Self {
        Self {
            canonical: lru::LruCache::new(CAPACITY),
            json: lru::LruCache::new(CAPACITY),
        }
    }

    /// Adds a schema passed as `json`, evicting the least recently used past [`MAX_JSON_BYTES`].
    fn insert_json(&mut self, text: &[u8], validator: Option<Arc<Validator<F>>>) {
        self.json.put(text.to_vec(), validator);
        while self.json.len() > 1
            && self.json.iter().map(|(text, _)| text.len()).sum::<usize>() > MAX_JSON_BYTES
        {
            self.json.pop_lru();
        }
    }
}

thread_local! {
    static SERDE_JSON: RefCell<Cache<SerdeJson>> = RefCell::new(Cache::new());
    static JSONB: RefCell<Cache<Jsonb>> = RefCell::new(Cache::new());
}

/// An instance representation with its own validator cache.
pub(crate) trait Cached: Json + Sized {
    fn cache() -> &'static LocalKey<RefCell<Cache<Self>>>;
}

impl Cached for SerdeJson {
    fn cache() -> &'static LocalKey<RefCell<Cache<Self>>> {
        &SERDE_JSON
    }
}

impl Cached for Jsonb {
    fn cache() -> &'static LocalKey<RefCell<Cache<Self>>> {
        &JSONB
    }
}

/// Returns the cached validator for `schema`, inserting one produced by `f` on a miss.
pub(super) fn get_or_insert<F: Cached>(
    schema: &str,
    f: impl FnOnce() -> Arc<Validator<F>>,
) -> Arc<Validator<F>> {
    F::cache().with_borrow_mut(|Cache { canonical: c, .. }| {
        if let Some(v) = c.get(schema) {
            return Arc::clone(v);
        }
        let validator = f();
        c.put(schema.to_owned(), Arc::clone(&validator));
        validator
    })
}

/// Returns the validator for a schema passed as `json`, compiling its `text` on a miss.
///
/// It is cached on the schema's second use, so a schema in regular use compiles twice. Caching it
/// on the first makes a query whose every row has a schema of its own about 10% slower.
pub(super) fn get_or_compile_json<F: Cached>(
    text: &[u8],
) -> Result<Arc<Validator<F>>, jsonschema::ValidationError<'static>> {
    F::cache().with_borrow_mut(|c| {
        let entry = c.json.get(text);
        if let Some(Some(v)) = entry {
            return Ok(Arc::clone(v));
        }
        let seen = entry.is_some();
        // Fails as `pgrx::Json` does on text that `json` stores but `serde_json` rejects.
        let schema =
            serde_json::from_slice(text).expect("datum must refer to a valid json varlena");
        let validator = Arc::new(jsonschema::options_for::<F>().build(&schema)?);
        c.insert_json(text, seen.then(|| Arc::clone(&validator)));
        Ok(validator)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_json_is_cached_on_second_use() {
        let text = br#"{"type":"integer"}"#;
        let [first, second, third] =
            std::array::from_fn(|_| get_or_compile_json::<Jsonb>(text).unwrap());
        assert_eq!(Arc::strong_count(&first), 1);
        assert!(Arc::ptr_eq(&second, &third));
    }

    #[test]
    fn test_json_text_is_bounded() {
        let mut cache = Cache::<Jsonb>::new();
        for byte in 0..3 {
            cache.insert_json(&vec![byte; MAX_JSON_BYTES / 2], None);
        }
        let kept: Vec<u8> = cache.json.iter().map(|(text, _)| text[0]).collect();
        assert_eq!(kept, [2, 1]);
        cache.insert_json(&vec![3; MAX_JSON_BYTES + 1], None);
        assert_eq!(cache.json.len(), 1);
    }
}
