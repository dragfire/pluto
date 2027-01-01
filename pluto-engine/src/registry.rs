use std::collections::HashMap;
use std::sync::Arc;

pub trait Named {
    fn name(&self) -> &str;
}

#[derive(Debug)]
pub struct Registry<T: ?Sized> {
    map: HashMap<String, Arc<T>>,
}

impl<T: ?Sized> Default for Registry<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: ?Sized> Registry<T> {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
        }
    }

    pub fn register(&mut self, key: impl Into<String>, item: Arc<T>) {
        self.map.insert(key.into(), item);
    }

    pub fn get(&self, key: &str) -> Option<Arc<T>> {
        self.map.get(key).cloned()
    }

    /// Whether nothing is registered. Callers use this to distinguish "built
    /// with some failures" from "built nothing at all".
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn items(&self) -> impl Iterator<Item = (&str, &Arc<T>)> {
        self.map.iter().map(|(key, item)| (key.as_str(), item))
    }

    pub fn values(&self) -> impl Iterator<Item = &Arc<T>> {
        self.map.values()
    }
}

impl<T: Named + ?Sized> Registry<T> {
    pub fn add(&mut self, item: Arc<T>) {
        let name = item.name().to_owned();
        self.register(name, item);
    }
}

impl<T: ?Sized> Clone for Registry<T> {
    fn clone(&self) -> Self {
        Self {
            map: self.map.clone(),
        }
    }
}
