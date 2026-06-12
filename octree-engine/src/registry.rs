use std::collections::HashMap;
use std::sync::Arc;

pub trait Named {
    fn name(&self) -> &'static str;
}

pub struct Registry<T: ?Sized> {
    items: HashMap<String, Arc<T>>,
}

impl<T: ?Sized> Registry<T> {
    pub fn new() -> Self {
        Self {
            items: HashMap::new(),
        }
    }

    pub fn register(&mut self, key: impl Into<String>, item: Arc<T>) {
        self.items.insert(key.into(), item);
    }

    pub fn get(&self, key: &str) -> Option<Arc<T>> {
        self.items.get(key).cloned()
    }

    pub fn items(&self) -> impl Iterator<Item = (&String, &Arc<T>)> {
        self.items.iter()
    }
}

impl<T: Named + ?Sized> Registry<T> {
    pub fn add(&mut self, item: Arc<T>) {
        let name = item.name();
        self.register(name, item);
    }
}
