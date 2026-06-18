use std::collections::HashMap;
use std::sync::Arc;

pub trait Named {
    fn name(&self) -> &'static str;
}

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

    pub fn items(&self) -> impl Iterator<Item = (&String, &Arc<T>)> {
        self.map.iter()
    }

    pub fn values(&self) -> impl Iterator<Item = &Arc<T>> {
        self.map.values()
    }
}

impl<T: Named + ?Sized> Registry<T> {
    pub fn add(&mut self, item: Arc<T>) {
        let name = item.name();
        self.register(name, item);
    }
}
