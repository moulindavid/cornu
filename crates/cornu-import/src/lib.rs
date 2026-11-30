pub mod curl;
pub mod discovery;
pub mod openapi;
pub mod postman;

use std::path::{Path, PathBuf};

use cornu_core::{Auth, KeyValue, Request};
use cornu_storage::{StorageError, Workspace};

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Unsupported(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    PostmanCollection,
    PostmanEnvironment,
    OpenApi,
    Curl,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::PostmanCollection => "Postman collection",
            Format::PostmanEnvironment => "Postman environment",
            Format::OpenApi => "OpenAPI / Swagger spec",
            Format::Curl => "curl command",
        }
    }
}

/// Recognizes what a file exported from another tool holds, from its content alone.
pub fn detect(text: &str) -> Option<Format> {
    if curl::is_curl(text) {
        return Some(Format::Curl);
    }
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => serde_yaml_ng::from_str(text).ok()?,
    };
    let object = value.as_object()?;
    if object.contains_key("openapi") || object.contains_key("swagger") {
        Some(Format::OpenApi)
    } else if object.contains_key("info") && object.contains_key("item") {
        Some(Format::PostmanCollection)
    } else if object
        .get("values")
        .is_some_and(serde_json::Value::is_array)
    {
        Some(Format::PostmanEnvironment)
    } else {
        None
    }
}

/// A collection read from another tool, not yet written to a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collection {
    pub root: ImportedFolder,
    /// Things that could not be imported faithfully, worth telling the user about.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportedFolder {
    pub name: String,
    pub variables: Vec<KeyValue>,
    pub auth: Auth,
    pub items: Vec<ImportedItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportedItem {
    Folder(ImportedFolder),
    Request(Request),
}

impl ImportedFolder {
    pub fn request_count(&self) -> usize {
        self.items
            .iter()
            .map(|item| match item {
                ImportedItem::Folder(folder) => folder.request_count(),
                ImportedItem::Request(_) => 1,
            })
            .sum()
    }

    /// Writes this folder, and everything in it, as a new folder inside `parent`.
    pub fn write_into(
        &self,
        workspace: &mut Workspace,
        parent: &Path,
    ) -> Result<PathBuf, StorageError> {
        let path = workspace.create_folder(parent, &self.name)?;
        if let Some(folder) = workspace.folder(&path) {
            let mut settings = folder.settings.clone();
            settings.variables.clone_from(&self.variables);
            settings.auth = self.auth.clone();
            workspace.update_folder(&path, settings)?;
        }
        for item in &self.items {
            match item {
                ImportedItem::Folder(folder) => {
                    folder.write_into(workspace, &path)?;
                }
                ImportedItem::Request(request) => {
                    workspace.create_request(&path, request.clone())?;
                }
            }
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_recognized_from_the_content() {
        let postman = r#"{"info": {"name": "Demo", "schema": "https://schema.getpostman.com/json/collection/v2.1.0/collection.json"}, "item": []}"#;
        assert_eq!(detect(postman), Some(Format::PostmanCollection));
        let environment = r#"{"name": "dev", "values": [{"key": "base", "value": "x"}]}"#;
        assert_eq!(detect(environment), Some(Format::PostmanEnvironment));
        assert_eq!(
            detect(r#"{"openapi": "3.0.0", "paths": {}}"#),
            Some(Format::OpenApi)
        );
        assert_eq!(detect("swagger: '2.0'\npaths: {}\n"), Some(Format::OpenApi));
        assert_eq!(
            detect("curl -X POST https://api.example/users"),
            Some(Format::Curl)
        );
        assert_eq!(detect(r#"{"hello": "world"}"#), None);
        assert_eq!(detect("just text"), None);
    }
}
