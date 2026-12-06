//! Where progress lines go. The binary prints them on stderr; tests hand in
//! one that drops them, so a failing test's output is the failure alone.

use std::fmt;
use std::sync::Arc;

#[derive(Clone)]
pub struct Log(Arc<dyn Fn(&str) + Send + Sync>);

impl Log {
    pub fn new(f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Log(Arc::new(f))
    }

    pub fn discard() -> Self {
        Log::new(|_| {})
    }

    pub fn line(&self, args: fmt::Arguments<'_>) {
        (self.0)(&args.to_string());
    }
}

impl fmt::Debug for Log {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Log")
    }
}
