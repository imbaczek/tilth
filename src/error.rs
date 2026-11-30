pub use crate::types::ScopeError;
pub use tilth_core::error::*;
#[must_use]
pub fn scope_io_error(scope: &std::path::Path, source: std::io::Error) -> TilthError {
    if source.kind() == std::io::ErrorKind::NotFound {
        return TilthError::IoError {
            path: scope.to_path_buf(),
            source: std::io::Error::new(
                source.kind(),
                format!(
                    "scope is not a valid directory{}",
                    crate::scope_suggestions::suggestion_suffix(scope)
                ),
            ),
        };
    }
    TilthError::from_io(scope, source, || None)
}
