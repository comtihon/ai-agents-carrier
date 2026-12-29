use std::marker::PhantomData;

use async_trait::async_trait;
use carrier_core::model::Document as Model;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Object, Result, Value};
use mongodb::bson::Document;

use super::{lock, Documents, Shared};
use crate::codec::{is_version, to_all_models, to_model, to_models, to_new_version, to_versioned, Addition};
use crate::indexes::unique_fields;
use crate::query::Condition;
use crate::{already_exists, not_unique};

/// Definitions of one type.
pub struct MemoryRepository<T> {
    documents: Shared<Documents>,
    model: PhantomData<fn() -> T>,
}

impl<T: Model> MemoryRepository<T> {
    pub(super) fn new(documents: Shared<Documents>) -> Self {
        Self { documents, model: PhantomData }
    }

    fn replace_where(&self, item: &T, condition: &Condition) -> Result<bool> {
        let new = to_new_version(item)?;
        let mut documents = lock(&self.documents);
        if !documents.get(item.id()).is_some_and(|stored| condition.matches(stored)) {
            return Ok(false);
        }
        store(&mut documents, item, new).map(|()| true)
    }
}

fn store<T: Model>(documents: &mut Documents, item: &T, new: Document) -> Result<()> {
    for field in unique_fields(T::COLLECTION) {
        if documents.iter().any(|(id, other)| id != item.id() && other.get(field) == new.get(field)) {
            return Err(not_unique(item));
        }
    }
    documents.insert(item.id().to_owned(), new);
    Ok(())
}

#[async_trait]
impl<T: Model> Repository<T> for MemoryRepository<T> {
    async fn get(&self, id: &str) -> Result<Option<T>> {
        let found = lock(&self.documents).get(id).cloned();
        found.map(to_model).transpose()
    }

    async fn list(&self) -> Result<Vec<T>> {
        let documents: Vec<_> = lock(&self.documents).values().cloned().collect();
        Ok(to_models(documents))
    }

    async fn list_all(&self) -> Result<Vec<T>> {
        let documents: Vec<_> = lock(&self.documents).values().cloned().collect();
        to_all_models(documents)
    }

    async fn find(&self, filter: Object) -> Result<Vec<T>> {
        let conditions = Condition::all(&filter)?;
        let matches = |d: &&Document| conditions.iter().all(|c| c.matches(d));
        let found: Vec<_> = lock(&self.documents).values().filter(matches).cloned().collect();
        Ok(to_models(found))
    }

    async fn insert(&self, item: &T) -> Result<()> {
        let new = to_new_version(item)?;
        let mut documents = lock(&self.documents);
        if documents.contains_key(item.id()) {
            return Err(already_exists(item));
        }
        store(&mut documents, item, new)
    }

    async fn put(&self, item: &T) -> Result<()> {
        let new = to_new_version(item)?;
        store(&mut lock(&self.documents), item, new)
    }

    async fn replace_if(&self, item: &T, field: &str, expected: &Value) -> Result<bool> {
        self.replace_where(item, &Condition::new(field, expected)?)
    }

    async fn delete(&self, id: &str) -> Result<bool> {
        Ok(lock(&self.documents).remove(id).is_some())
    }

    async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<T>>> {
        let found = lock(&self.documents).get(id).cloned();
        found.map(to_versioned).transpose()
    }

    async fn replace_version(&self, item: &T, version: &Value) -> Result<bool> {
        self.replace_where(item, &is_version(version)?)
    }

    async fn add(&self, item: &T, counters: &[&str]) -> Result<()> {
        let addition = Addition::of(item, counters)?;
        let new = to_new_version(item)?;
        let mut documents = lock(&self.documents);
        match documents.get_mut(item.id()) {
            Some(stored) => addition.apply(stored),
            None => store(&mut documents, item, new),
        }
    }
}
