use anyhow::{Context as _, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::io::Write as _;
use std::path::Path;
use uuid::Uuid;

pub const ZED_TABLE_MIME: &str = "application/vnd.zed.table+json";

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MultilineString(pub String);

impl MultilineString {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for MultilineString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for MultilineString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl Serialize for MultilineString {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.0.is_empty() {
            let empty: [&str; 0] = [];
            return empty.serialize(serializer);
        }
        let lines: Vec<String> = self
            .0
            .split_inclusive('\n')
            .map(ToString::to_string)
            .collect();
        lines.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MultilineString {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawMultiline {
            Single(String),
            Lines(Vec<String>),
        }

        match RawMultiline::deserialize(deserializer)? {
            RawMultiline::Single(text) => Ok(Self(text)),
            RawMultiline::Lines(lines) => Ok(Self(lines.concat())),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableOutputData {
    pub columns: Vec<String>,
    #[serde(default)]
    pub dtypes: Vec<String>,
    #[serde(default)]
    pub index: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total_rows: usize,
    pub total_cols: usize,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub type_label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct MimeBundle {
    #[serde(flatten)]
    pub data: Map<String, Value>,
}

impl MimeBundle {
    pub fn get_text(&self, mime: &str) -> Option<String> {
        let value = self.data.get(mime)?;
        match value {
            Value::String(s) => Some(s.clone()),
            Value::Array(items) => {
                let mut combined = String::new();
                for item in items {
                    if let Some(piece) = item.as_str() {
                        combined.push_str(piece);
                    }
                }
                Some(combined)
            }
            other => Some(other.to_string()),
        }
    }

    pub fn get_table(&self) -> Option<TableOutputData> {
        let value = self.data.get(ZED_TABLE_MIME)?;
        serde_json::from_value(value.clone()).ok()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "output_type")]
pub enum CellOutput {
    #[serde(rename = "stream")]
    Stream {
        name: String,
        text: MultilineString,
    },
    #[serde(rename = "display_data")]
    DisplayData {
        data: MimeBundle,
        #[serde(default)]
        metadata: Map<String, Value>,
    },
    #[serde(rename = "execute_result")]
    ExecuteResult {
        #[serde(default)]
        execution_count: Option<u64>,
        data: MimeBundle,
        #[serde(default)]
        metadata: Map<String, Value>,
    },
    #[serde(rename = "error")]
    Error {
        ename: String,
        evalue: String,
        #[serde(default)]
        traceback: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CellType {
    Code,
    Markdown,
    Raw,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NotebookCell {
    #[serde(default = "generate_cell_id")]
    pub id: String,
    pub cell_type: CellType,
    #[serde(default)]
    pub source: MultilineString,
    #[serde(default)]
    pub metadata: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<CellOutput>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl NotebookCell {
    pub fn new_code(source: impl Into<String>) -> Self {
        Self {
            id: generate_cell_id(),
            cell_type: CellType::Code,
            source: MultilineString::new(source),
            metadata: Map::new(),
            execution_count: None,
            outputs: Some(Vec::new()),
            extra: Map::new(),
        }
    }

    pub fn new_markdown(source: impl Into<String>) -> Self {
        Self {
            id: generate_cell_id(),
            cell_type: CellType::Markdown,
            source: MultilineString::new(source),
            metadata: Map::new(),
            execution_count: None,
            outputs: None,
            extra: Map::new(),
        }
    }
}

pub fn generate_cell_id() -> String {
    let raw = Uuid::new_v4().simple().to_string();
    raw[..8].to_string()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NotebookFile {
    pub cells: Vec<NotebookCell>,
    #[serde(default)]
    pub metadata: Map<String, Value>,
    #[serde(default = "default_nbformat")]
    pub nbformat: u32,
    #[serde(default = "default_nbformat_minor")]
    pub nbformat_minor: u32,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_nbformat() -> u32 {
    4
}

fn default_nbformat_minor() -> u32 {
    5
}

impl NotebookFile {
    pub fn empty_python() -> Self {
        let mut metadata = Map::new();
        metadata.insert(
            "kernelspec".to_string(),
            serde_json::json!({
                "display_name": "Python 3",
                "language": "python",
                "name": "python3"
            }),
        );
        metadata.insert(
            "language_info".to_string(),
            serde_json::json!({
                "name": "python",
                "file_extension": ".py",
                "mimetype": "text/x-python"
            }),
        );

        Self {
            cells: Vec::new(),
            metadata,
            nbformat: 4,
            nbformat_minor: 5,
            extra: Map::new(),
        }
    }

    pub fn from_json_str(contents: &str) -> Result<Self> {
        if contents.trim().is_empty() {
            return Ok(Self::empty_python());
        }
        let mut notebook: NotebookFile =
            serde_json::from_str(contents).context("failed to parse .ipynb JSON")?;
        for cell in &mut notebook.cells {
            if cell.id.is_empty() {
                cell.id = generate_cell_id();
            }
            if cell.cell_type == CellType::Code && cell.outputs.is_none() {
                cell.outputs = Some(Vec::new());
            }
        }
        Ok(notebook)
    }

    pub fn to_json_string(&self) -> Result<String> {
        let mut json =
            serde_json::to_string_pretty(self).context("failed to serialize notebook JSON")?;
        json.push('\n');
        Ok(json)
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read notebook {}", path.display()))?;
        Self::from_json_str(&contents)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let serialized = self.to_json_string()?;
        let mut temp_file = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("failed to create temp file in {}", parent.display()))?;
        temp_file
            .write_all(serialized.as_bytes())
            .context("failed to write notebook contents")?;
        temp_file
            .as_file()
            .sync_all()
            .context("failed to flush notebook file")?;
        temp_file
            .persist(path)
            .map_err(|error| error.error)
            .with_context(|| format!("failed to save notebook to {}", path.display()))?;
        Ok(())
    }

    pub fn kernelspec_name(&self) -> Option<&str> {
        self.metadata
            .get("kernelspec")
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_notebook_roundtrips_without_cells() -> Result<()> {
        let notebook = NotebookFile::empty_python();
        assert!(notebook.cells.is_empty());
        assert_eq!(notebook.kernelspec_name(), Some("python3"));
        let empty_file = tempfile::NamedTempFile::new()?;
        notebook.save_atomic(empty_file.path())?;
        assert_eq!(NotebookFile::load_from_path(empty_file.path())?, notebook);
        Ok(())
    }

    #[test]
    fn test_ipynb_roundtrip_and_outputs() -> Result<()> {
        let sample = r##"{
  "cells": [
    {
      "cell_type": "markdown",
      "id": "md001",
      "metadata": {},
      "source": ["# Hello Colab\n", "Second line"]
    },
    {
      "cell_type": "code",
      "id": "code001",
      "execution_count": 3,
      "metadata": {"collapsed": false},
      "outputs": [
        {"output_type": "stream", "name": "stdout", "text": ["hi\n"]},
        {
          "output_type": "execute_result",
          "execution_count": 3,
          "metadata": {},
          "data": {"text/plain": ["42"]}
        }
      ],
      "source": ["x = 40 + 2\n", "x"]
    }
  ],
  "metadata": {
    "kernelspec": {"display_name": "Python 3", "language": "python", "name": "python3"}
  },
  "nbformat": 4,
  "nbformat_minor": 5
}"##;

        let parsed = NotebookFile::from_json_str(sample)?;
        assert_eq!(parsed.cells.len(), 2);
        assert_eq!(parsed.cells[0].cell_type, CellType::Markdown);
        assert_eq!(parsed.cells[0].source.as_str(), "# Hello Colab\nSecond line");
        assert_eq!(parsed.cells[1].execution_count, Some(3));
        assert_eq!(parsed.cells[1].outputs.as_ref().map(Vec::len), Some(2));
        assert_eq!(parsed.kernelspec_name(), Some("python3"));

        let temp = tempfile::NamedTempFile::new()?;
        parsed.save_atomic(temp.path())?;
        let reloaded = NotebookFile::load_from_path(temp.path())?;
        assert_eq!(parsed, reloaded);
        Ok(())
    }
}
