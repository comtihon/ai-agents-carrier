use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use tokio::fs;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::already_exists;
use crate::codec::to_document;
use crate::query::Condition;

/// Holds the id of its directory; hidden, so that no workflow can have the name.
const PLACE: &str = ".carrier-id";

/// Workflow definitions as `<id>.yaml` files of one directory, for deployments
/// that keep them in version control or a mounted ConfigMap.
///
/// Writes work where the file system allows them. Changes are atomic within
/// this process only.
pub struct WorkflowFiles {
    directory: PathBuf,
    /// Marks every definition that does not say otherwise as read-only.
    readonly: bool,
    writing: Mutex<()>,
}

fn failed(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| match e.kind() {
        ErrorKind::PermissionDenied => Error::Forbidden(format!("workflow file {}: {e}", path.display())),
        _ => Error::Unavailable(format!("workflow file {}: {e}", path.display())),
    }
}

impl WorkflowFiles {
    pub fn new(directory: impl Into<PathBuf>, readonly: bool) -> Self {
        Self { directory: directory.into(), readonly, writing: Mutex::new(()) }
    }

    /// [`failed`] for changes.
    fn unwritten<'a>(&'a self, path: &'a Path) -> impl Fn(std::io::Error) -> Error + 'a {
        move |e| match e.kind() {
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => {
                let directory = std::path::absolute(&self.directory).unwrap_or_else(|_| self.directory.clone());
                Error::Forbidden(format!(
                    "carrier cannot write to the workflow directory {}: {e}; make it writable for carrier's user, \
                     or set WORKFLOW_BACKEND=mongodb",
                    directory.display()
                ))
            }
            _ => failed(path)(e),
        }
    }

    async fn read_place(&self) -> Result<Option<String>> {
        let path = self.directory.join(PLACE);
        match fs::read_to_string(&path).await {
            Ok(id) if id.trim().is_empty() => {
                Err(Error::Unavailable(format!("{} is empty: delete it and restart carrier", path.display())))
            }
            Ok(id) => Ok(Some(id.trim().to_owned())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed(&path)(e)),
        }
    }

    /// The id comes from clients; it must not name a file elsewhere.
    fn path(&self, id: &str) -> Result<PathBuf> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        if id.is_empty() || id.starts_with('.') || !id.chars().all(allowed) {
            return Err(Error::Invalid(format!(
                "workflow id {id:?} cannot be a file name: use letters, digits, '.', '_' and '-'"
            )));
        }
        Ok(self.directory.join(format!("{id}.yaml")))
    }

    async fn paths(&self) -> Result<Vec<PathBuf>> {
        let mut entries = match fs::read_dir(&self.directory).await {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries.map_err(failed(&self.directory))?,
        };
        let mut paths = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(failed(&self.directory))? {
            let path = entry.path();
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            if !hidden && path.extension().is_some_and(|e| e == "yaml") {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(paths)
    }

    async fn load(&self, path: &Path) -> Result<Option<WorkflowDefinition>> {
        let text = match fs::read_to_string(path).await {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            text => text.map_err(failed(path))?,
        };
        let metadata = fs::metadata(path).await.map_err(failed(path))?;
        let modified: DateTime<Utc> = metadata.modified().map_err(failed(path))?.into();
        let created = metadata.created().map_or(modified, DateTime::<Utc>::from);
        let parse = || -> std::result::Result<WorkflowDefinition, String> {
            let mut fields: Object = serde_norway::from_str(&text).map_err(|e| e.to_string())?;
            // `ui:` with nothing after it means "not set".
            fields.retain(|_, value| !value.is_null());
            fields.entry("readonly").or_insert(self.readonly.into());
            fields.insert("created_at".into(), created.to_rfc3339().into());
            fields.insert("updated_at".into(), modified.to_rfc3339().into());
            serde_json::from_value(Value::Object(fields)).map_err(|e| e.to_string())
        };
        parse().map(Some).map_err(|e| Error::Invalid(format!("workflow file {}: {e}", path.display())))
    }

    async fn save(&self, item: &WorkflowDefinition) -> Result<()> {
        let path = self.path(&item.id)?;
        let mut fields = serde_json::to_value(item).map_err(Error::internal)?;
        if let Some(fields) = fields.as_object_mut() {
            // The file's own times count; `readonly` is this store's setting.
            for name in ["created_at", "updated_at"] {
                fields.shift_remove(name);
            }
            fields.retain(|_, value| !value.is_null());
        }
        let text = serde_norway::to_string(&fields).map_err(Error::internal)?;
        fs::create_dir_all(&self.directory).await.map_err(self.unwritten(&self.directory))?;
        let partial = self.directory.join(format!(".{}.partial", item.id));
        fs::write(&partial, text).await.map_err(self.unwritten(&partial))?;
        fs::rename(&partial, &path).await.map_err(self.unwritten(&path))
    }
}

#[async_trait]
impl Repository<WorkflowDefinition> for WorkflowFiles {
    /// Also finds a definition whose file is named differently.
    async fn get(&self, id: &str) -> Result<Option<WorkflowDefinition>> {
        if let Ok(path) = self.path(id) {
            if let Some(found) = self.load(&path).await?.filter(|found| found.id == id) {
                return Ok(Some(found));
            }
        }
        Ok(self.list().await?.into_iter().find(|item| item.id == id))
    }

    /// Files that cannot be read are logged and left out.
    async fn list(&self) -> Result<Vec<WorkflowDefinition>> {
        let mut items = Vec::new();
        for path in self.paths().await? {
            match self.load(&path).await {
                Ok(item) => items.extend(item),
                Err(e) => tracing::error!("{e}"),
            }
        }
        Ok(items)
    }

    async fn list_all(&self) -> Result<Vec<WorkflowDefinition>> {
        let mut items = Vec::new();
        for path in self.paths().await? {
            items.extend(self.load(&path).await?);
        }
        Ok(items)
    }

    async fn find(&self, filter: Object) -> Result<Vec<WorkflowDefinition>> {
        let conditions = Condition::all(&filter)?;
        let mut items = self.list().await?;
        items.retain(|item| to_document(item).is_ok_and(|d| conditions.iter().all(|c| c.matches(&d))));
        Ok(items)
    }

    async fn insert(&self, item: &WorkflowDefinition) -> Result<()> {
        let _writing = self.writing.lock().await;
        if self.get(&item.id).await?.is_some() {
            return Err(already_exists(item));
        }
        self.save(item).await
    }

    async fn put(&self, item: &WorkflowDefinition) -> Result<()> {
        let _writing = self.writing.lock().await;
        self.save(item).await
    }

    async fn replace_if(&self, item: &WorkflowDefinition, field: &str, expected: &Value) -> Result<bool> {
        let condition = Condition::new(field, expected)?;
        let _writing = self.writing.lock().await;
        let Some(stored) = self.get(&item.id).await? else { return Ok(false) };
        if !condition.matches(&to_document(&stored)?) {
            return Ok(false);
        }
        self.save(item).await.map(|()| true)
    }

    async fn delete(&self, id: &str) -> Result<bool> {
        let path = self.path(id)?;
        let _writing = self.writing.lock().await;
        match fs::remove_file(&path).await {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(self.unwritten(&path)(e)),
        }
    }

    /// The version is the whole content, with the time of the file.
    async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<WorkflowDefinition>>> {
        let Some(item) = self.get(id).await? else { return Ok(None) };
        let version = serde_json::to_value(&item).map_err(Error::internal)?;
        Ok(Some(Versioned { item, version }))
    }

    async fn replace_version(&self, item: &WorkflowDefinition, version: &Value) -> Result<bool> {
        let _writing = self.writing.lock().await;
        if self.get_versioned(&item.id).await?.is_none_or(|stored| stored.version != *version) {
            return Ok(false);
        }
        self.save(item).await.map(|()| true)
    }

    /// Created on first use. Of processes that do so at the same time, one wins.
    async fn place(&self) -> Result<Option<String>> {
        if let Some(id) = self.read_place().await? {
            return Ok(Some(id));
        }
        let id = Uuid::new_v4().simple().to_string();
        let (path, partial) = (self.directory.join(PLACE), self.directory.join(format!("{PLACE}.{id}.partial")));
        fs::create_dir_all(&self.directory).await.map_err(self.unwritten(&self.directory))?;
        fs::write(&partial, &id).await.map_err(self.unwritten(&partial))?;
        // A link never replaces a file, a rename does; not every file system has links.
        match fs::hard_link(&partial, &path).await {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => {
                fs::rename(&partial, &path).await.map_err(self.unwritten(&path))?;
            }
            _ => fs::remove_file(&partial).await.map_err(self.unwritten(&partial))?,
        }
        self.read_place().await
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;
    use tempfile::{tempdir, TempDir};

    use super::*;

    const STEP: &str = "steps:\n  - {id: s1, type: llm, output_key: out, user_template: '{request}'}\n";

    fn write(directory: &TempDir, name: &str, text: &str) {
        std::fs::write(directory.path().join(name), text).unwrap();
    }

    fn definition(id: &str) -> WorkflowDefinition {
        let fields = json!({
            "id": id, "name": "My Workflow", "steps": [{"id": "s1", "type": "llm", "output_key": "answer"}],
            "on_finish": [{"id": "f", "type": "slack"}], "brain_access": "read", "fail_on_quota": false,
            "visibility": "team", "team_id": "t", "default_key": "k",
        });
        serde_json::from_value(fields).unwrap()
    }

    #[tokio::test]
    async fn reads_yaml_files_and_skips_broken_ones() {
        let directory = tempdir().unwrap();
        write(&directory, "b.yaml", &format!("id: b\nname: B\nui:\n{STEP}"));
        write(&directory, "a.yaml", &format!("id: other-name\nreadonly: false\n{STEP}"));
        write(&directory, "broken.yaml", "id: broken\nsteps: [{");
        write(&directory, "notes.txt", "id: c");
        let files = WorkflowFiles::new(directory.path(), true);
        let items = files.list().await.unwrap();
        assert_eq!(
            items.iter().map(|i| (i.id.as_str(), i.readonly)).collect::<Vec<_>>(),
            [("other-name", false), ("b", true)]
        );
        let b = files.get("b").await.unwrap().unwrap();
        assert_eq!((b.name.as_str(), b.steps.len(), b.enabled), ("B", 1, true));
        assert!(Utc::now() - b.updated_at < chrono::Duration::minutes(1));
        assert_eq!(files.get("other-name").await.unwrap().unwrap().id, "other-name");
        assert_eq!(files.get("a").await.unwrap(), None);
        let error = files.get("broken").await.unwrap_err().to_string();
        assert!(error.contains("broken.yaml"), "{error}");
        assert_eq!(files.find(json!({"name": "B"}).as_object().unwrap().clone()).await.unwrap(), [b]);
    }

    #[tokio::test]
    async fn a_missing_directory_is_empty_and_created_on_write() {
        let directory = tempdir().unwrap();
        let files = WorkflowFiles::new(directory.path().join("graphs/nested"), false);
        assert!(files.list().await.unwrap().is_empty());
        assert_eq!(files.get("w").await.unwrap(), None);
        assert!(!files.delete("w").await.unwrap());
        files.insert(&definition("w")).await.unwrap();
        assert!(directory.path().join("graphs/nested/w.yaml").exists());
    }

    #[tokio::test]
    async fn written_definitions_come_back_whole() {
        let directory = tempdir().unwrap();
        let files = WorkflowFiles::new(directory.path(), false);
        let original = definition("w");
        files.insert(&original).await.unwrap();
        let read = files.get("w").await.unwrap().unwrap();
        let times = (read.created_at, read.updated_at);
        let text = std::fs::read_to_string(directory.path().join("w.yaml")).unwrap();
        let places = ["\nname:", "\nsteps:", "\non_finish:"].map(|field| text.find(field).unwrap());
        assert!(text.starts_with("id:") && places.is_sorted(), "fields keep their order for version control: {text}");
        assert_eq!(read, WorkflowDefinition { created_at: times.0, updated_at: times.1, ..original.clone() });
        assert!(matches!(files.insert(&original).await, Err(Error::Conflict(_))));

        let renamed = WorkflowDefinition { name: "New".into(), ..original };
        assert!(!files.replace_if(&renamed, "name", &json!("Other")).await.unwrap());
        assert!(files.replace_if(&renamed, "name", &json!("My Workflow")).await.unwrap());
        assert!(!files.replace_if(&definition("none"), "name", &json!("x")).await.unwrap());
        assert_eq!(files.list().await.unwrap()[0].name, "New");
        let read = files.get_versioned("w").await.unwrap().unwrap();
        let again = WorkflowDefinition { name: "Again".into(), ..read.item };
        assert!(files.replace_version(&again, &read.version).await.unwrap());
        assert!(!files.replace_version(&again, &read.version).await.unwrap());
        assert!(files.delete("w").await.unwrap());
        assert!(files.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_directory_has_one_lasting_id() {
        let directory = tempdir().unwrap();
        let graphs = directory.path().join("graphs");
        let replicas: Vec<_> = (0..8).map(|_| WorkflowFiles::new(&graphs, false)).collect();
        let ids = futures::future::try_join_all(replicas.iter().map(|files| files.place())).await.unwrap();
        assert!(ids[0].is_some() && ids.iter().all(|id| *id == ids[0]), "{ids:?}");
        assert_eq!(WorkflowFiles::new(&graphs, false).place().await.unwrap(), ids[0]);
        assert!(replicas[0].list().await.unwrap().is_empty());
        assert_eq!(std::fs::read_dir(&graphs).unwrap().count(), 1, "nothing is left over");
        let other = WorkflowFiles::new(directory.path().join("other"), false);
        assert_ne!(other.place().await.unwrap(), ids[0]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_that_cannot_be_written_says_what_to_do() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempdir().unwrap();
        write(&directory, "a.yaml", &format!("id: a\n{STEP}"));
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let files = WorkflowFiles::new(directory.path(), false);
        let expected = format!(
            "carrier cannot write to the workflow directory {}: Permission denied (os error 13); make it writable \
             for carrier's user, or set WORKFLOW_BACKEND=mongodb",
            directory.path().display()
        );
        assert_eq!(files.place().await, Err(Error::Forbidden(expected.clone())));
        assert_eq!(files.insert(&definition("w")).await, Err(Error::Forbidden(expected.clone())));
        assert_eq!(files.delete("a").await, Err(Error::Forbidden(expected)));
        assert_eq!(files.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_id_cannot_name_a_file_elsewhere() {
        let directory = tempdir().unwrap();
        write(&directory, "secret.yaml", &format!("id: secret\n{STEP}"));
        let files = WorkflowFiles::new(directory.path().join("graphs"), false);
        for id in ["../secret", "..", "a/b", "a\\b", ".hidden", ""] {
            assert_eq!(files.get(id).await.unwrap(), None, "{id}");
            assert!(matches!(files.put(&definition(id)).await, Err(Error::Invalid(_))), "{id}");
            assert!(matches!(files.delete(id).await, Err(Error::Invalid(_))), "{id}");
        }
    }
}
