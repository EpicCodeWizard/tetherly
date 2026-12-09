//! The shared CUDA context with both video features: the old gpu-shared examples as library
//! entries taking a line sink.

use std::sync::Arc;

pub mod together;
pub mod warm_start;

/// Where the lines go (one call per line).
pub type Sink = Arc<dyn Fn(&str) + Send + Sync>;
