use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use cornu_core::runner::{Row, Step, StepResult};
use cornu_core::{AssertSource, Assertion, Operator};
use serde_json::{Value, json};

use crate::report;

pub fn parse_expect(text: &str) -> Result<String, String> {
    let valid = |status: &str| {
        status.len() == 3
            && status
                .chars()
                .all(|c| c.is_ascii_digit() || c.eq_ignore_ascii_case(&'x'))
    };
    let statuses: Vec<_> = text.split(',').map(str::trim).collect();
    if statuses.iter().all(|status| valid(status)) {
        Ok(statuses.join(","))
    } else {
        Err(format!("expected statuses like 2xx,409, got {text:?}"))
    }
}

/// In place of the 2xx rule and of the requests' own status tests.
pub fn expect(steps: &mut [Step], statuses: &str) {
    for step in steps {
        let assertions = &mut step.request.assertions;
        assertions.retain(|assertion| assertion.source != AssertSource::Status);
        assertions.push(Assertion::new(
            AssertSource::Status,
            "",
            Operator::OneOf,
            statuses,
        ));
    }
}

/// One JSON line per request, written as soon as it completes so a stopped run can resume.
pub struct Log {
    path: PathBuf,
    file: File,
    /// The CSV row number (from 1, data rows only) of each iteration.
    rows: Vec<usize>,
    variables: Vec<Row>,
}

impl Log {
    pub fn open(path: &Path, rows: Vec<usize>, variables: Vec<Row>) -> Result<Self, String> {
        let file = File::options()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| format!("could not open {}: {error}", path.display()))?;
        Ok(Self {
            path: path.to_owned(),
            file,
            rows,
            variables,
        })
    }

    pub fn write(&mut self, result: &StepResult, names: &[String]) -> Result<(), String> {
        let variables: BTreeMap<_, _> = self
            .variables
            .get(result.iteration)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let mut line = json!({
            "row": self.rows.get(result.iteration),
            "step": result.step,
            "name": names.get(result.step),
            "passed": result.passed(),
            "variables": variables,
        });
        match &result.outcome {
            Ok(response) => {
                line["status"] = json!(response.status);
                line["elapsed_ms"] = json!(report::millis(response.elapsed));
                let failed: Vec<_> = result
                    .assertions
                    .iter()
                    .filter_map(|assertion| {
                        let error = assertion.error.as_deref()?;
                        Some(format!("{}: {error}", assertion.description))
                    })
                    .collect();
                if !failed.is_empty() {
                    line["failed"] = json!(failed);
                }
            }
            Err(error) => line["error"] = json!(error.to_string()),
        }
        writeln!(self.file, "{line}")
            .map_err(|error| format!("could not write {}: {error}", self.path.display()))
    }
}

/// The rows whose every step passed at their last attempt in an earlier log.
pub fn passed_rows(path: &Path, steps: usize) -> Result<HashSet<usize>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    let mut last: HashMap<usize, HashMap<u64, bool>> = HashMap::new();
    for line in text.lines() {
        let Ok(line) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let (Some(row), Some(step)) = (line["row"].as_u64(), line["step"].as_u64()) else {
            continue;
        };
        let passed = line["passed"].as_bool().unwrap_or(false);
        last.entry(row as usize).or_default().insert(step, passed);
    }
    Ok(last
        .into_iter()
        .filter(|(_, steps_passed)| {
            steps_passed.len() == steps && steps_passed.values().all(|passed| *passed)
        })
        .map(|(row, _)| row)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expect_accepts_status_patterns_only() {
        assert_eq!(parse_expect("2xx, 409").unwrap(), "2xx,409");
        assert!(parse_expect("ok").is_err());
        assert!(parse_expect("20").is_err());
        assert!(parse_expect("2xx,").is_err());
    }

    #[test]
    fn rows_pass_when_every_step_passed_last_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        assert!(passed_rows(&path, 2).unwrap().is_empty());
        std::fs::write(
            &path,
            [
                r#"{"row":1,"step":0,"passed":true}"#,
                r#"{"row":1,"step":1,"passed":true}"#,
                r#"{"row":2,"step":0,"passed":true}"#,
                r#"{"row":2,"step":1,"passed":false}"#,
                r#"{"row":3,"step":0,"passed":true}"#,
                r#"{"row":4,"step":0,"passed":false}"#,
                r#"{"row":4,"step":1,"passed":true}"#,
                r#"{"row":4,"step":0,"passed":true}"#,
                "cut sho",
            ]
            .join("\n"),
        )
        .unwrap();
        assert_eq!(passed_rows(&path, 2).unwrap(), HashSet::from([1, 4]));
    }
}
