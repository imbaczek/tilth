pub use crate::types::ScopeError;
pub use tilth_core::error::*;
#[must_use]
pub fn scope_io_error(scope: &std::path::Path, source: std::io::Error) -> TilthError {
    if source.kind() == std::io::ErrorKind::NotFound {
        return TilthError::InvalidQuery {
            query: scope.display().to_string(),
            reason: format!(
                "scope \"{}\" is not a valid directory{}",
                scope.display(),
                crate::scope_suggestions::suggestion_suffix(scope)
            ),
        };
    }
    TilthError::from_io(scope, source, || None)
}
