// Read filesystem metadata and text records.
use std::fs;
// Borrow paths for lookups and own paths that must be stored.
use std::path::{Path, PathBuf};

// Use the ownership categories shared with the daemon.
use camera_core::CaptureOwner;
// Decode the packaged JSON policy into Rust records.
use serde::Deserialize;
// Derive standard error handling for this module.
use thiserror::Error;

// Load system policy from the package location regardless of the caller’s working directory.
pub const TRUSTED_BROKER_POLICY_PATH: &str = "/usr/share/lensguard/trusted-brokers-v1.json";

// Generate error formatting and conversions from the annotated variants.
#[derive(Debug, Error)]
// Keep configuration failures distinct for the service diagnostics.
pub enum PolicyError {
    // Include the filesystem reason in the message.
    #[error("failed to read trusted-broker policy: {0}")]
    // Preserve the original read error.
    Read(#[from] std::io::Error),
    // Identify invalid policy syntax.
    #[error("trusted-broker policy is malformed: {0}")]
    // Keep the parser’s location information.
    Parse(#[from] serde_json::Error),
    // Show the version that the installed observer cannot interpret.
    #[error("unsupported trusted-broker policy schema {0}")]
    // Retain that schema number for callers.
    Version(u16),
    // Explain why the policy cannot classify brokers.
    #[error("trusted-broker policy contains no broker executable paths")]
    // Represent missing brokers or incomplete entries.
    Empty,
}

// Allow Serde to decode this policy record and retain a copy for inspection.
#[derive(Clone, Debug, Deserialize)]
// Treat unrecognized policy keys as configuration errors.
#[serde(deny_unknown_fields)]
// Describe the entire trusted broker configuration.
pub struct TrustedBrokerPolicy {
    // Select the policy format independently of the IPC version.
    schema_version: u16,
    // List brokers eligible for suppression.
    brokers: Vec<TrustedBroker>,
}

// Allow Serde to decode this policy record and retain a copy for inspection.
#[derive(Clone, Debug, Deserialize)]
// Treat unrecognized policy keys as configuration errors.
#[serde(deny_unknown_fields)]
// Group alternate installation paths for one broker.
struct TrustedBroker {
    // Require a nonblank policy identifier.
    id: String,
    // Store exact executable paths for this broker.
    executable_paths: Vec<PathBuf>,
}

// Keep policy validation and classification together.
impl TrustedBrokerPolicy {
    /// Load the package’s broker list at startup. A missing or unreadable file prevents monitoring
    /// until the service can load valid policy.
    ///
    /// Call without arguments before starting the monitor. The path is fixed by the system package.
    ///
    /// Returns a validated policy or a read, parsing or policy validation error.
    pub fn load() -> Result<Self, PolicyError> {
        // Read the document as UTF-8 before parsing it.
        Self::from_json(&fs::read_to_string(TRUSTED_BROKER_POLICY_PATH)?)
    }

    /// Decode and validate the policy before accepting any broker. Every record needs a name and at
    /// least one path in a supported schema.
    ///
    /// Pass the entire policy document as json. Use this parser for both installed configuration
    /// and test fixtures.
    ///
    /// Returns the decoded policy or an error identifying invalid syntax, incompatible schema or
    /// incomplete configuration.
    pub fn from_json(json: &str) -> Result<Self, PolicyError> {
        // Reject malformed values and unexpected fields.
        let policy: Self = serde_json::from_str(json)?;
        // Only the first policy format is understood.
        if policy.schema_version != 1 {
            // Report the unsupported version.
            return Err(PolicyError::Version(policy.schema_version));
        }
        // Require at least one configured broker.
        if policy.brokers.is_empty()
            // Check the individual records as well.
            || policy
                // Inspect the broker list.
                .brokers
                // Borrow each record while validating it.
                .iter()
                // Reject blank identifiers and absent path lists.
                .any(|broker| broker.id.trim().is_empty() || broker.executable_paths.is_empty())
        {
            // Refuse to use a partial policy.
            return Err(PolicyError::Empty);
        }
        // Return the validated broker list.
        Ok(policy)
    }

    /// Resolve the executable of the process that started capture. Missing identity information
    /// keeps the application out of direct session reports.
    ///
    /// Call on the loaded policy with the observed thread group ID as `process_id`. Check process
    /// lifetime around this lookup.
    ///
    /// Returns the direct, verified broker or unknown ownership category. An unreadable executable
    /// yields unknown.
    pub fn classify_process(&self, process_id: u32) -> CaptureOwner {
        // Read the kernel’s executable link while the process exists.
        let Ok(executable) = fs::read_link(format!("/proc/{process_id}/exe")) else {
            // Avoid guessing a name when the link is inaccessible.
            return CaptureOwner::Unknown;
        };
        // Classify by full path with a separate file check.
        self.classify_executable_with(&executable, |path| {
            // Verify the live executable against the installed file.
            super::identity::matches_installed(process_id, path)
        })
    }

    /// Decide whether a verified path belongs to a configured broker. A matching filename elsewhere
    /// stays direct, while a failed check at a trusted path leaves ownership unknown.
    ///
    /// Use the loaded policy with the resolved executable path and a `trusted_identity` callback that
    /// verifies the installed file. The callback runs only for listed paths.
    ///
    /// Returns broker ownership for a verified match, unknown for a failed match and direct for
    /// other paths.
    fn classify_executable_with(
        // Consult the loaded policy.
        &self,
        // Use the full path reported by procfs.
        executable: &Path,
        // Allow tests to supply a deterministic identity check.
        trusted_identity: impl Fn(&Path) -> bool,
        // Return the ownership category used for routing.
    ) -> CaptureOwner {
        // Consider each configured broker.
        for broker in &self.brokers {
            // Look for an exact match among this broker’s paths.
            if broker
                // Include all configured installation locations.
                .executable_paths
                // Inspect paths without copying them.
                .iter()
                // Compare the entire path.
                .any(|path| path == executable)
            {
                // Require file identity even when the path matches.
                return if trusted_identity(executable) {
                    // Suppress verified broker activity.
                    CaptureOwner::BrokerOwned
                // Handle the alternative case.
                } else {
                    // Keep a mismatched file out of both trusted and direct reports.
                    CaptureOwner::Unknown
                };
            }
        }

        // No broker path matched this application.
        CaptureOwner::Direct
    }
}

// Keep these fixtures out of the installed binary.
#[cfg(test)]
// Exercise this module in isolation.
mod tests {
    // Borrow paths without allocating another string.
    use std::path::Path;

    // Use the ownership categories shared with the daemon.
    use camera_core::CaptureOwner;

    // Test the parser and its typed failures.
    use super::{PolicyError, TrustedBrokerPolicy};

    // Run this check in the Rust test harness.
    #[test]
    /// Check two policy errors separately. An unsupported schema takes priority over an empty list
    /// in the same document.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer rejects_unknown_schema_and_empty_policy`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn rejects_unknown_schema_and_empty_policy() {
        // Check the returned variant and its contents.
        assert!(matches!(
            // Supply an unknown version with no brokers.
            TrustedBrokerPolicy::from_json(r#"{"schema_version":2,"brokers":[]}"#),
            // Expect the version number to survive the error.
            Err(PolicyError::Version(2))
        ));
        // Check the returned variant and its contents.
        assert!(matches!(
            // Repeat with the supported version.
            TrustedBrokerPolicy::from_json(r#"{"schema_version":1,"brokers":[]}"#),
            // Expect a missing-policy-content error.
            Err(PolicyError::Empty)
        ));
    }

    // Run this check in the Rust test harness.
    #[test]
    /// Test exact path matching independently of inode verification. A lookalike basename must
    /// never earn broker suppression.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer exact_trusted_path_and_same_name_lookalike_are_distinct`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn exact_trusted_path_and_same_name_lookalike_are_distinct() {
        // Build a minimal single-path policy.
        let policy = TrustedBrokerPolicy::from_json(
            // Trust only the shell at the configured location.
            r#"{"schema_version":1,"brokers":[{"id":"broker","executable_paths":["/bin/sh"]}]}"#,
        )
        // Fail the test if this operation did not succeed.
        .unwrap();
        // Compare the observed value with the expected result.
        assert_eq!(
            // Simulate an exact match with verified identity.
            policy.classify_executable_with(Path::new("/bin/sh"), |_| true),
            // This is the sole trusted case.
            CaptureOwner::BrokerOwned
        );
        // Compare the observed value with the expected result.
        assert_eq!(
            // Fail the file check at the configured location.
            policy.classify_executable_with(Path::new("/bin/sh"), |_| false),
            // A path alone cannot establish trust.
            CaptureOwner::Unknown
        );
        // Compare the observed value with the expected result.
        assert_eq!(
            // Give an unrelated file the same basename.
            policy.classify_executable_with(Path::new("/tmp/sh"), |_| true),
            // The alternate path is still a direct app.
            CaptureOwner::Direct
        );
        // Compare the observed value with the expected result.
        assert_eq!(
            // Try an ordinary executable outside the list.
            policy.classify_executable_with(Path::new("/opt/direct-camera"), |_| false),
            // It needs no broker identity check.
            CaptureOwner::Direct
        );
    }
}
