use std::marker::PhantomData;

use async_trait::async_trait;
use carrier_core::model::Document as Model;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Object, Result, Value};
use futures::TryStreamExt;
use mongodb::bson::{doc, Document};
use mongodb::error::Error as MongoError;
use mongodb::Collection;

use super::error::{duplicate_key, fault};
use super::row::Row;
use crate::codec::{is_version, to_all_models, to_models, to_new_version, to_versioned, Addition};
use crate::query::{to_filter, Condition};
use crate::{already_exists, not_unique};

/// Definitions of one type, one document each, `_id` being the id.
pub struct MongoRepository<T> {
    collection: Collection<Row>,
    model: PhantomData<fn() -> T>,
}

impl<T: Model> MongoRepository<T> {
    pub(super) fn new(collection: Collection<Row>) -> Self {
        Self { collection, model: PhantomData }
    }

    async fn select(&self, filter: Document) -> Result<Vec<T>> {
        let cursor = self.collection.find(filter).sort(doc! {"_id": 1}).await.map_err(fault(T::COLLECTION))?;
        Ok(to_models(cursor.map_ok(Document::from).try_collect::<Vec<_>>().await.map_err(fault(T::COLLECTION))?))
    }

    async fn replace_where(&self, item: &T, condition: Condition) -> Result<bool> {
        let mut filter = to_filter([condition]);
        filter.insert("$and", vec![doc! {"_id": item.id()}]);
        let result = self.collection.replace_one(filter, Row(to_new_version(item)?)).await;
        Ok(result.map_err(Self::write_error(item))?.matched_count == 1)
    }

    fn write_error(item: &T) -> impl Fn(MongoError) -> carrier_core::Error + '_ {
        move |error| match duplicate_key(&error) {
            Some(message) if message.contains(" _id_ ") => already_exists(item),
            Some(_) => not_unique(item),
            None => fault(&format!("{} '{}'", T::KIND, item.id()))(error),
        }
    }
}

#[async_trait]
impl<T: Model> Repository<T> for MongoRepository<T> {
    async fn get(&self, id: &str) -> Result<Option<T>> {
        Ok(self.get_versioned(id).await?.map(|found| found.item))
    }

    async fn list(&self) -> Result<Vec<T>> {
        self.select(Document::new()).await
    }

    async fn list_all(&self) -> Result<Vec<T>> {
        let cursor = self.collection.find(Document::new()).sort(doc! {"_id": 1}).await.map_err(fault(T::COLLECTION))?;
        to_all_models(cursor.map_ok(Document::from).try_collect::<Vec<_>>().await.map_err(fault(T::COLLECTION))?)
    }

    async fn find(&self, filter: Object) -> Result<Vec<T>> {
        self.select(to_filter(Condition::all(&filter)?)).await
    }

    async fn insert(&self, item: &T) -> Result<()> {
        self.collection.insert_one(Row(to_new_version(item)?)).await.map_err(Self::write_error(item))?;
        Ok(())
    }

    async fn put(&self, item: &T) -> Result<()> {
        let document = Row(to_new_version(item)?);
        let replace = || self.collection.replace_one(doc! {"_id": item.id()}, &document).upsert(true);
        let result = match replace().await {
            // Two first writes raced on the insert; the document exists now.
            Err(e) if duplicate_key(&e).is_some_and(|m| m.contains(" _id_ ")) => replace().await,
            result => result,
        };
        result.map_err(Self::write_error(item))?;
        Ok(())
    }

    async fn replace_if(&self, item: &T, field: &str, expected: &Value) -> Result<bool> {
        self.replace_where(item, Condition::new(field, expected)?).await
    }

    async fn delete(&self, id: &str) -> Result<bool> {
        let result = self.collection.delete_one(doc! {"_id": id}).await.map_err(fault(T::COLLECTION))?;
        Ok(result.deleted_count == 1)
    }

    async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<T>>> {
        let found = self.collection.find_one(doc! {"_id": id}).await.map_err(fault(T::COLLECTION))?;
        found.map(|row| to_versioned(row.0)).transpose()
    }

    async fn replace_version(&self, item: &T, version: &Value) -> Result<bool> {
        self.replace_where(item, is_version(version)?).await
    }

    async fn add(&self, item: &T, counters: &[&str]) -> Result<()> {
        let Addition { counters, others, revision } = Addition::of(item, counters)?;
        let update = doc! {"$inc": counters, "$setOnInsert": others, "$set": revision};
        let add = || self.collection.update_one(doc! {"_id": item.id()}, update.clone()).upsert(true);
        let result = match add().await {
            // Two first writes raced on the insert; the document exists now.
            Err(e) if duplicate_key(&e).is_some_and(|m| m.contains(" _id_ ")) => add().await,
            result => result,
        };
        result.map_err(Self::write_error(item))?;
        Ok(())
    }
}
