//! Per-session state shared by SGP calls.

use std::collections::VecDeque;

/// Maximum number of symbol handles retained by one session.
pub const MAX_SESSION_HANDLES: usize = 256;

/// Result of resolving a symbol handle within its session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandleLookup {
    /// The handle still names this symbol.
    Found(String),
    /// The session issued this handle but no longer retains it.
    Evicted,
    /// The handle was malformed or never issued in this session.
    Unknown,
}

/// Session-scoped handles and the active ref used by SGP.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SgpSessionState {
    next_index: usize,
    handles: VecDeque<(usize, String)>,
    capacity: Option<usize>,
    active_ref: Option<String>,
}

impl SgpSessionState {
    /// Create a session with a smaller handle cache when needed.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: Some(capacity.clamp(1, MAX_SESSION_HANDLES)),
            ..Self::default()
        }
    }

    /// Assign or refresh a handle for a symbol.
    pub fn insert_handle(&mut self, symbol_id: &str) -> String {
        if let Some(position) = self.handles.iter().position(|(_, id)| id == symbol_id)
            && let Some(entry) = self.handles.remove(position)
        {
            let index = entry.0;
            self.handles.push_back(entry);
            return format!("@s{index}");
        }

        let Some(index) = self.next_index.checked_add(1) else {
            return symbol_id.to_owned();
        };
        self.next_index = index;
        if self.handles.len() == self.capacity.unwrap_or(MAX_SESSION_HANDLES) {
            self.handles.pop_front();
        }
        self.handles.push_back((index, symbol_id.to_owned()));
        format!("@s{index}")
    }

    /// Resolve a handle and refresh it if still retained.
    pub fn get_handle(&mut self, handle: &str) -> HandleLookup {
        let Some(index) = handle
            .strip_prefix("@s")
            .and_then(|index| index.parse::<usize>().ok())
        else {
            return HandleLookup::Unknown;
        };
        if let Some(position) = self.handles.iter().position(|(issued, _)| *issued == index)
            && let Some(entry) = self.handles.remove(position)
        {
            let symbol_id = entry.1.clone();
            self.handles.push_back(entry);
            return HandleLookup::Found(symbol_id);
        }
        if (1..=self.next_index).contains(&index) {
            HandleLookup::Evicted
        } else {
            HandleLookup::Unknown
        }
    }

    /// Return the session's remembered ref.
    #[must_use]
    pub fn active_ref(&self) -> Option<&str> {
        self.active_ref.as_deref()
    }

    /// Remember the ref to use on subsequent calls.
    pub fn set_active_ref(&mut self, ref_name: impl Into<String>) {
        self.active_ref = Some(ref_name.into());
    }

    /// Forget cached handles and the ref while keeping old handle numbers retired.
    pub fn clear(&mut self) {
        self.handles.clear();
        self.active_ref = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{HandleLookup, SgpSessionState};

    #[test]
    fn reused_handles_refresh_lru_order() {
        let mut session = SgpSessionState::with_capacity(2);
        assert_eq!(session.insert_handle("first"), "@s1");
        assert_eq!(session.insert_handle("second"), "@s2");
        assert_eq!(session.insert_handle("first"), "@s1");
        assert_eq!(session.insert_handle("third"), "@s3");
        assert_eq!(session.get_handle("@s2"), HandleLookup::Evicted);
        assert_eq!(
            session.get_handle("@s1"),
            HandleLookup::Found("first".into())
        );
        assert_eq!(session.insert_handle("fourth"), "@s4");
        assert_eq!(session.get_handle("@s3"), HandleLookup::Evicted);
        assert_eq!(session.insert_handle("second"), "@s5");
        assert_eq!(session.get_handle("@s2"), HandleLookup::Evicted);
        for unknown in ["@s0", "@s6", "@sfoo", "first"] {
            assert_eq!(session.get_handle(unknown), HandleLookup::Unknown);
        }
    }

    #[test]
    fn clear_forgets_the_active_ref_and_retires_handles() {
        let mut session = SgpSessionState::default();
        assert_eq!(session.active_ref(), None);
        session.set_active_ref("feature");
        assert_eq!(session.active_ref(), Some("feature"));
        assert_eq!(session.insert_handle("first"), "@s1");

        session.clear();
        assert_eq!(session.active_ref(), None);
        assert_eq!(session.get_handle("@s1"), HandleLookup::Evicted);
        assert_eq!(session.insert_handle("first"), "@s2");
    }
}
