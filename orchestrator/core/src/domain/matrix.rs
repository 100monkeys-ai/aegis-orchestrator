// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A container step's matrix (AEGIS ADR-050, Update of 2026-12-19, E6, and
//! second Update of 2026-12-31, E17).
//!
//! A step with a matrix is run once for each combination of its axes' values,
//! a cell. Registration makes the cells, each a parallel step with the values
//! filled in, so what is checked, counted and sent to the worker is what runs.
//! The step as it was written is kept beside them.

use std::collections::{BTreeMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::workflow::ContainerRunConfig;

/// The most cells a matrix may have.
pub const MAX_CELLS: usize = 256;

/// The most combinations looked at before `exclude`, so that a short manifest
/// cannot ask for endless work.
const MAX_COMBINATIONS: usize = 65_536;

/// A value of an axis. It is compared and filled in as its text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum MatrixValue {
    Flag(bool),
    Number(serde_json::Number),
    Text(String),
}

impl MatrixValue {
    pub fn text(&self) -> String {
        match self {
            Self::Flag(flag) => flag.to_string(),
            Self::Number(number) => number.to_string(),
            Self::Text(text) => text.clone(),
        }
    }
}

/// An axis and its values, in the order they are written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Axis {
    pub name: String,
    pub values: Vec<MatrixValue>,
}

/// Values of some or all axes, by the axis.
pub type Assignment = BTreeMap<String, MatrixValue>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Matrix {
    /// A list, because a stored object does not keep the order of its keys.
    pub axes: Vec<Axis>,
    pub include: Vec<Assignment>,
    pub exclude: Vec<Assignment>,
    /// Whether the first cell that fails cancels the others.
    pub fail_fast: bool,
}

/// A cell's values as text, by axis, in the order of the axes.
type Cell<'a> = Vec<(&'a str, String)>;

fn matches(entry: &Assignment, cell: &Cell) -> bool {
    entry.iter().all(|(axis, value)| {
        let value = value.text();
        cell.iter()
            .any(|(name, text)| *name == axis.as_str() && *text == value)
    })
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl Matrix {
    fn refuse_malformed(&self) -> Result<(), String> {
        if self.axes.is_empty() {
            return Err("the matrix names no axis".to_string());
        }
        for axis in &self.axes {
            let name = &axis.name;
            if !is_identifier(name) {
                return Err(format!(
                    "the matrix's axis '{name}' is not named by letters, digits and '_' alone, the first no digit"
                ));
            }
            if axis.values.is_empty() {
                return Err(format!("the matrix's axis '{name}' has no value"));
            }
        }
        for (field, entries) in [("exclude", &self.exclude), ("include", &self.include)] {
            for entry in entries {
                if entry.is_empty() {
                    return Err(format!("an entry of {field} is empty"));
                }
                if let Some(name) = entry.keys().find(|name| !self.has_axis(name)) {
                    return Err(format!(
                        "{field} names '{name}', which is no axis of the matrix"
                    ));
                }
            }
        }
        let of_axes = self.axes.iter().flat_map(|axis| &axis.values);
        let of_entries = self.include.iter().chain(&self.exclude);
        for value in of_axes.chain(of_entries.flat_map(|entry| entry.values())) {
            let text = value.text();
            if text.contains("{{") || text.contains("}}") {
                return Err(format!(
                    "the matrix's value '{text}' holds {{{{ or }}}}, and a value is no template"
                ));
            }
        }
        Ok(())
    }

    fn has_axis(&self, name: &str) -> bool {
        self.axes.iter().any(|axis| axis.name == name)
    }

    /// The product of the axes in the order they are written, without what
    /// `exclude` matches and with each entry of `include`.
    fn cells(&self) -> Result<Vec<Cell<'_>>, String> {
        self.refuse_malformed()?;
        let combinations = self.axes.iter().fold(1_usize, |count, axis| {
            count.saturating_mul(axis.values.len())
        });
        if combinations > MAX_COMBINATIONS {
            return Err(format!(
                "the matrix makes more than {MAX_COMBINATIONS} combinations before exclude"
            ));
        }
        let mut cells: Vec<Cell<'_>> = vec![Vec::new()];
        for axis in &self.axes {
            let mut longer = Vec::with_capacity(cells.len() * axis.values.len());
            for cell in &cells {
                for value in &axis.values {
                    let mut cell = cell.clone();
                    cell.push((axis.name.as_str(), value.text()));
                    longer.push(cell);
                }
            }
            cells = longer;
        }
        for entry in &self.exclude {
            cells.retain(|cell| !matches(entry, cell));
        }
        if cells.len() + self.include.len() > MAX_CELLS {
            return Err(format!("the matrix has more than {MAX_CELLS} cells"));
        }
        for entry in &self.include {
            let cell: Cell<'_> = self
                .axes
                .iter()
                .filter_map(|axis| Some((axis.name.as_str(), entry.get(&axis.name)?.text())))
                .collect();
            if cells.iter().any(|there| matches(entry, there)) {
                return Err(format!(
                    "an entry of include matches a cell that is there already, so it would add nothing: {}",
                    said(&cell)
                ));
            }
            cells.push(cell);
        }
        if cells.is_empty() {
            return Err("the matrix has no cell: exclude matches every one".to_string());
        }
        Ok(cells)
    }
}

fn said(cell: &Cell) -> String {
    let values: Vec<String> = cell
        .iter()
        .map(|(axis, value)| format!("{axis}: {value}"))
        .collect();
    values.join(", ")
}

/// What of a cell's name a value makes.
fn key_part(value: &str) -> String {
    let kept = |c: char| match c {
        'a'..='z' | '0'..='9' | '_' => c,
        _ => '_',
    };
    value.to_lowercase().chars().map(kept).collect()
}

/// A step as it is written with its matrix.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixStep {
    /// The step, its values not filled in, with its state's cache and
    /// artifacts.
    pub step: ContainerRunConfig,
    pub matrix: Matrix,
}

impl MatrixStep {
    /// The step of each cell, or why there are none to run.
    pub fn steps(&self) -> Result<Vec<ContainerRunConfig>, String> {
        self.refuse_values_elsewhere()?;
        let mut names = HashSet::new();
        let mut steps = Vec::new();
        for cell in self.matrix.cells()? {
            let step = self.step_of(&cell)?;
            if !names.insert(step.name.clone()) {
                return Err(format!(
                    "two cells of the matrix have the same name, '{}'",
                    step.name
                ));
            }
            steps.push(step);
        }
        Ok(steps)
    }

    fn step_of(&self, cell: &Cell) -> Result<ContainerRunConfig, String> {
        let key: Vec<String> = cell.iter().map(|(_, value)| key_part(value)).collect();
        let name = format!("{}-{}", self.step.name, key.join("-"));
        let fill = |place: &str, text: &mut String| -> Result<(), String> {
            *text = self
                .filled(text, cell)
                .map_err(|why| format!("the {place} of cell '{name}' {why}"))?;
            Ok(())
        };
        let mut step = self.step.clone();
        fill("image", &mut step.image)?;
        for word in &mut step.command {
            fill("command", word)?;
        }
        // By name, so the same manifest is always refused with the same
        // sentence.
        let mut env: Vec<(&String, &mut String)> = step.env.iter_mut().collect();
        env.sort_by_key(|(variable, _)| *variable);
        for (variable, text) in env {
            fill(&format!("variable {variable}"), text)?;
        }
        if let Some(workdir) = &mut step.workdir {
            fill("workdir", workdir)?;
        }
        if let Some(cache) = &mut step.cache {
            fill("cache's key", &mut cache.key)?;
            for key in &mut cache.restore_keys {
                fill("cache's restore key", key)?;
            }
        }
        if let Some(artifacts) = &mut step.artifacts {
            fill("artifacts' name", &mut artifacts.name)?;
        }
        step.name = name;
        Ok(step)
    }

    /// `text` with the values of `cell` in it, and every other template as it
    /// was.
    fn filled(&self, text: &str, cell: &Cell) -> Result<String, String> {
        let mut filled = String::with_capacity(text.len());
        let mut blocks = 0_usize;
        for piece in pieces(text) {
            let template = match piece {
                Piece::Text(text) => {
                    filled.push_str(text);
                    continue;
                }
                Piece::Template(template) => template,
            };
            if !names_the_matrix(template.inside) {
                blocks = template.blocks_after(blocks);
                filled.push_str(template.whole);
                continue;
            }
            let axis = template
                .inside
                .strip_prefix("matrix.")
                .filter(|axis| is_identifier(axis))
                .filter(|_| blocks == 0 && matches!(template.braces, 2 | 3))
                .ok_or_else(|| {
                    "names the matrix in another way: a value is written {{matrix.<axis>}}, with no space, helper or block"
                        .to_string()
                })?;
            match cell.iter().find(|(name, _)| *name == axis) {
                Some((_, value)) => filled.push_str(value),
                None if self.matrix.has_axis(axis) => {
                    return Err(format!(
                        "names the axis '{axis}', which this cell has no value for"
                    ));
                }
                None => {
                    return Err(format!(
                        "names a value the matrix does not have: it has no axis '{axis}'"
                    ));
                }
            }
        }
        Ok(filled)
    }

    /// Refuses a value in a field it is not filled in.
    fn refuse_values_elsewhere(&self) -> Result<(), String> {
        if self.step.name.trim().is_empty() {
            return Err("ContainerRun.name cannot be empty".to_string());
        }
        if text_names_the_matrix(&self.step.name) {
            return Err(
                "the step's name cannot hold a value of the matrix: each cell's name ends in its values"
                    .to_string(),
            );
        }
        let mut rest = self.step.clone();
        rest.image.clear();
        rest.command.clear();
        rest.env.values_mut().for_each(String::clear);
        rest.workdir = None;
        if let Some(cache) = &mut rest.cache {
            cache.key.clear();
            cache.restore_keys.clear();
        }
        if let Some(artifacts) = &mut rest.artifacts {
            artifacts.name.clear();
        }
        let rest = serde_json::to_value(&rest).map_err(|e| e.to_string())?;
        if json_names_the_matrix(&rest) {
            return Err(
                "a value of the matrix may stand only in the image, the command, the env's values, the workdir, the cache's key and restore_keys and the artifacts' name"
                    .to_string(),
            );
        }
        Ok(())
    }
}

/// A text's template.
struct Template<'a> {
    /// With its braces.
    whole: &'a str,
    inside: &'a str,
    /// How many open and close it: 2, 3, or 4 for a raw block; 0 for one that
    /// is not closed.
    braces: usize,
}

impl Template<'_> {
    /// How many blocks are open after it when `open` were before.
    fn blocks_after(&self, open: usize) -> usize {
        let inside = self.inside.trim_matches('~').trim();
        let inverted = inside
            .strip_prefix('^')
            .is_some_and(|name| !name.is_empty());
        if inside.starts_with('/') {
            open.saturating_sub(1)
        } else if inside.starts_with('#') || inverted || self.braces == 4 {
            open + 1
        } else {
            open
        }
    }
}

enum Piece<'a> {
    Text(&'a str),
    Template(Template<'a>),
}

/// `text` cut at its templates. One that is not closed goes to the end.
fn pieces(text: &str) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("{{") {
        let (before, opened) = rest.split_at(at);
        let braces = opened.bytes().take_while(|b| *b == b'{').count().min(4);
        let inside = &opened[braces..];
        pieces.push(Piece::Text(before));
        let Some(end) = inside.find(&"}".repeat(braces)) else {
            pieces.push(Piece::Template(Template {
                whole: opened,
                inside,
                braces: 0,
            }));
            return pieces;
        };
        let (whole, after) = opened.split_at(braces + end + braces);
        pieces.push(Piece::Template(Template {
            whole,
            inside: &inside[..end],
            braces,
        }));
        rest = after;
    }
    pieces.push(Piece::Text(rest));
    pieces
}

/// Whether `path`, a name in a template, is the matrix or a part of it.
fn is_of_the_matrix(path: &str) -> bool {
    const FROM_THE_ROOT: [&str; 7] = ["@root.", "@root/", "this.", "this/", "../", "./", "/"];
    let mut path = path;
    while let Some(rest) = FROM_THE_ROOT
        .iter()
        .find_map(|start| path.strip_prefix(start))
    {
        path = rest;
    }
    path.strip_prefix("matrix")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '/', '[']))
}

/// Whether a template names the matrix, outside of a text in quotes.
fn names_the_matrix(inside: &str) -> bool {
    let mut quote = None;
    let mut path = String::new();
    for c in inside.chars().chain([' ']) {
        if quote.is_some() {
            if quote == Some(c) {
                quote = None;
            }
        } else if c.is_alphanumeric() || "_-.@/[]".contains(c) {
            path.push(c);
        } else {
            if is_of_the_matrix(&path) {
                return true;
            }
            path.clear();
            quote = Some(c).filter(|c| matches!(c, '"' | '\''));
        }
    }
    false
}

fn text_names_the_matrix(text: &str) -> bool {
    pieces(text).iter().any(|piece| match piece {
        Piece::Text(_) => false,
        Piece::Template(template) => names_the_matrix(template.inside),
    })
}

/// Whether any text of `value` has a template that names the matrix.
pub fn json_names_the_matrix(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::String(text) => text_names_the_matrix(text),
        Value::Array(items) => items.iter().any(json_names_the_matrix),
        Value::Object(fields) => fields
            .iter()
            .any(|(name, field)| text_names_the_matrix(name) || json_names_the_matrix(field)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}
