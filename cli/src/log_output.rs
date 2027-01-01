// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How much this process logs, in which form, and where to besides stdout.
//!
//! The level is the first of these that is set: `RUST_LOG`, `--log-level` or
//! `AEGIS_LOG_LEVEL`, and the daemon's `spec.observability.logging.level`;
//! else `info`. The daemon's format is `AEGIS_LOG_FORMAT`, else
//! `spec.observability.logging.format`, else text. Its log goes to stdout
//! always (AEGIS ADR-057), and to `spec.observability.logging.file` as well.
//!
//! A value that cannot be applied stops nothing: the next one stands, and the
//! log says so once it is there.
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Resolves the log settings `init_logging` installs

use aegis_orchestrator_core::domain::node_config::LoggingConfig;
use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::sync::Arc;
use tracing::level_filters::LevelFilter;
use tracing::Subscriber;
use tracing_subscriber::fmt::{self, MakeWriter};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, Layer};

type BoxedLayer<S> = Box<dyn Layer<S> + Send + Sync>;

/// Whether a setting's text is a level it can be set to.
type Reads = fn(&str) -> bool;

#[derive(Clone, Copy)]
enum LogFormat {
    Text,
    Json,
}

impl LogFormat {
    fn read(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "text" => Some(Self::Text),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// What the process was started with, before its configuration file.
pub(crate) struct Asked {
    rust_log: Option<String>,
    level: Option<String>,
    format: Option<String>,
}

impl Asked {
    /// The variables of this process, and `level`, its `--log-level`.
    pub(crate) fn of_this_process(level: Option<&str>) -> Self {
        Self {
            rust_log: std::env::var(EnvFilter::DEFAULT_ENV).ok(),
            level: level.map(str::to_string),
            format: std::env::var("AEGIS_LOG_FORMAT").ok(),
        }
    }
}

pub(crate) struct LogOutput {
    filter: String,
    format: LogFormat,
    file: Option<Arc<File>>,
    not_applied: Vec<String>,
}

impl LogOutput {
    /// `settings` are the daemon's. A command has none: it prints for the
    /// person who runs it, as text and on stdout alone.
    pub(crate) fn new(asked: &Asked, settings: Option<&LoggingConfig>) -> Self {
        let mut not_applied = Vec::new();

        let levels: [(&str, Option<&str>, Reads); 3] = [
            ("RUST_LOG", asked.rust_log.as_deref(), is_filter),
            (
                "--log-level (AEGIS_LOG_LEVEL)",
                set(asked.level.as_deref()),
                is_level_or_filter,
            ),
            (
                "spec.observability.logging.level",
                set(settings.map(|s| s.level.as_str())),
                is_level,
            ),
        ];
        let mut filter = None;
        for (name, value, reads) in levels {
            let Some(value) = value else { continue };
            if reads(value) {
                filter.get_or_insert(value);
            } else {
                not_applied.push(format!(
                    "{name} is {value:?}, which is none of error, warn, info, debug and trace; it is not applied"
                ));
            }
        }

        let mut format = None;
        if let Some(settings) = settings {
            for (name, value) in [
                ("AEGIS_LOG_FORMAT", set(asked.format.as_deref())),
                (
                    "spec.observability.logging.format",
                    set(Some(settings.format.as_str())),
                ),
            ] {
                let Some(value) = value else { continue };
                match LogFormat::read(value) {
                    Some(read) => {
                        format.get_or_insert(read);
                    }
                    None => not_applied.push(format!(
                        "{name} is {value:?}, which is neither json nor text; it is not applied"
                    )),
                }
            }
        }

        let file = set(settings.and_then(|s| s.file.as_deref())).and_then(|path| {
            match OpenOptions::new().create(true).append(true).open(path) {
                Ok(file) => Some(Arc::new(file)),
                Err(error) => {
                    not_applied.push(format!(
                        "spec.observability.logging.file is {path:?}, which cannot be opened ({error}); the log goes to stdout alone"
                    ));
                    None
                }
            }
        });

        Self {
            filter: filter.unwrap_or("info").to_string(),
            format: format.unwrap_or(LogFormat::Text),
            file,
            not_applied,
        }
    }

    /// The level's filter. Each layer holds one of its own.
    pub(crate) fn filter(&self) -> Result<EnvFilter> {
        EnvFilter::try_new(crate::with_own_modules_level(&self.filter))
            .context("Failed to create log filter")
    }

    /// The layers that write the log: to the file, if there is one, and to
    /// `stdout`. The file's is first: the first one to see a span writes its
    /// fields for both, and a file holds no colours.
    pub(crate) fn layers<S, W>(&self, stdout: W) -> Result<Vec<BoxedLayer<S>>>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
        W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
    {
        let mut layers = Vec::new();
        if let Some(file) = &self.file {
            let layer = match self.format {
                LogFormat::Text => fmt::layer::<S>()
                    .with_target(false)
                    .compact()
                    .with_ansi(false)
                    .with_writer(Arc::clone(file))
                    .with_filter(self.filter()?)
                    .boxed(),
                LogFormat::Json => json_layer(Arc::clone(file), self.filter()?),
            };
            layers.push(layer);
        }
        layers.push(match self.format {
            LogFormat::Text => fmt::layer::<S>()
                .with_target(false)
                .compact()
                .with_writer(stdout)
                .with_filter(self.filter()?)
                .boxed(),
            LogFormat::Json => json_layer(stdout, self.filter()?),
        });
        Ok(layers)
    }

    /// Say which values were not applied, now that there is a log; on stderr
    /// where the log leaves warnings out.
    pub(crate) fn warn_of_values_not_applied(&self) {
        for value in &self.not_applied {
            if tracing::enabled!(tracing::Level::WARN) {
                tracing::warn!("{value}");
            } else {
                eprintln!("{value}");
            }
        }
    }
}

/// One object a line: `timestamp`, `level`, `target`, `fields` with the
/// `message` among them, and `spans` where the line is inside some.
fn json_layer<S, W>(writer: W, filter: EnvFilter) -> BoxedLayer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    fmt::layer::<S>()
        .json()
        .with_current_span(false)
        .with_writer(writer)
        .with_filter(filter)
        .boxed()
}

/// A blank value is one that is not set.
fn set(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn is_level(value: &str) -> bool {
    value.parse::<LevelFilter>().is_ok()
}

fn is_filter(value: &str) -> bool {
    EnvFilter::try_new(crate::with_own_modules_level(value)).is_ok()
}

/// A single word that is no level would be read as a module's name, and the
/// log would be empty.
fn is_level_or_filter(value: &str) -> bool {
    is_level(value) || (value.contains('=') && is_filter(value))
}
