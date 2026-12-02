//! Portable public instance names and the backend identities derived from them.
//!
//! The byte scanner is the single acceptance gate. A UTF-8 string accepted
//! by it consists entirely of ASCII bytes, so its byte length is its character
//! length. The two backend identities are constructed only from `InstanceName`.

#[cfg(any(target_os = "macos", test))]
use std::borrow::Borrow;
#[cfg(any(target_os = "macos", test))]
use std::ffi::OsStr;
use std::fmt;
#[cfg(any(target_os = "macos", test))]
use std::ops::Deref;
#[cfg(any(target_os = "macos", test))]
use std::path::Path;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

pub const MAX_INSTANCE_NAME_LEN: usize = 58;
pub const MAX_LIMA_VM_NAME_LEN: usize = 76;
pub const MAX_GUEST_HOSTNAME_LEN: usize = 63;
pub const DERIVED_NAME_PREFIX: &str = "coop-";

const _: () = {
    assert!(MAX_INSTANCE_NAME_LEN + DERIVED_NAME_PREFIX.len() <= MAX_LIMA_VM_NAME_LEN);
    assert!(MAX_INSTANCE_NAME_LEN + DERIVED_NAME_PREFIX.len() <= MAX_GUEST_HOSTNAME_LEN);
};

/// Validated instance name. Construction guarantees the name matches
/// `[a-zA-Z0-9]+(?:-[a-zA-Z0-9]+)*` with at most 58 bytes, so downstream
/// code can use its spelling without re-checking. Host-dependent socket path
/// limits are checked separately during instance allocation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InstanceName(String);

impl InstanceName {
    pub fn new(name: &str) -> Result<Self> {
        validate_instance_name(name)?;
        Ok(Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InstanceName {
    #[mutants::skip] // equivalent: trivial forwarder; a test would duplicate the as_str() coverage above
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for InstanceName {
    #[mutants::skip] // equivalent: trivial forwarder; a test would duplicate the as_str() coverage above
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for InstanceName {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl Serialize for InstanceName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InstanceName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(&s).map_err(serde::de::Error::custom)
    }
}

fn validate_instance_name(name: &str) -> Result<()> {
    match name_issue(name.as_bytes()) {
        None => Ok(()),
        Some(NameIssue::Empty) => bail!("Instance name must not be empty"),
        Some(NameIssue::TooLong) => bail!(
            "Instance name too long ({} bytes, max {MAX_INSTANCE_NAME_LEN})",
            name.len()
        ),
        Some(NameIssue::InvalidByte(index)) => {
            // The first invalid byte in a UTF-8 string begins a character.
            let c = name
                .get(index..)
                .and_then(|tail| tail.chars().next())
                .unwrap_or('\u{FFFD}');
            let mut msg = format!(
                "Instance name contains invalid character '{c}' \
                 (allowed: a-z, A-Z, 0-9, '-')"
            );
            if looks_like_path(name) {
                msg.push_str(
                    ".\nIf you meant to create or reconnect to a project environment, \
                     use `coop up <PATH>`",
                );
            }
            bail!(msg)
        }
        Some(NameIssue::LeadingHyphen) => bail!("Instance name must not start with '-'"),
        Some(NameIssue::TrailingHyphen) => bail!("Instance name must not end with '-'"),
        Some(NameIssue::AdjacentHyphens) => {
            bail!("Instance name must not contain adjacent '-' characters")
        }
    }
}

/// Whether a rejected instance name looks like the user typed a filesystem
/// path by mistake (e.g. `coop start ~/projects/foo`). Used only to enrich
/// the validation error with a hint toward `coop up <PATH>`.
fn looks_like_path(name: &str) -> bool {
    name.contains('/') || name.starts_with('~')
}

/// Borrowed proof-carrying view of a portable name. Parsing never edits bytes.
/// The exact language is `[A-Za-z0-9]+(-[A-Za-z0-9]+)*`, at most 58 bytes.
/// Invalid UTF-8 cannot be accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ValidatedNameBytes<'a>(&'a [u8]);

impl<'a> ValidatedNameBytes<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        if name_issue(bytes).is_none() {
            Some(Self(bytes))
        } else {
            None
        }
    }

    fn as_bytes(self) -> &'a [u8] {
        self.0
    }
}

enum NameIssue {
    Empty,
    TooLong,
    InvalidByte(usize),
    LeadingHyphen,
    TrailingHyphen,
    AdjacentHyphens,
}

fn name_issue(bytes: &[u8]) -> Option<NameIssue> {
    if bytes.is_empty() {
        return Some(NameIssue::Empty);
    }
    if bytes.len() > MAX_INSTANCE_NAME_LEN {
        return Some(NameIssue::TooLong);
    }
    // Keep scanning after a separator error so an invalid character wins.
    let mut previous_hyphen = false;
    let mut adjacent_hyphens = false;
    for (index, &byte) in bytes.iter().enumerate() {
        match byte {
            b'-' => {
                adjacent_hyphens |= previous_hyphen;
                previous_hyphen = true;
            }
            byte if byte.is_ascii_alphanumeric() => previous_hyphen = false,
            _ => return Some(NameIssue::InvalidByte(index)),
        }
    }
    if bytes[0] == b'-' {
        Some(NameIssue::LeadingHyphen)
    } else if previous_hyphen {
        Some(NameIssue::TrailingHyphen)
    } else if adjacent_hyphens {
        Some(NameIssue::AdjacentHyphens)
    } else {
        None
    }
}

/// Validated Lima VM identity, including coop's prefix.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LimaVmName(String);

#[cfg(any(target_os = "macos", test))]
impl LimaVmName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(any(target_os = "macos", test))]
impl From<&InstanceName> for LimaVmName {
    fn from(name: &InstanceName) -> Self {
        Self(format!("{DERIVED_NAME_PREFIX}{name}"))
    }
}

#[cfg(any(target_os = "macos", test))]
impl Deref for LimaVmName {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

#[cfg(any(target_os = "macos", test))]
impl AsRef<OsStr> for LimaVmName {
    fn as_ref(&self) -> &OsStr {
        OsStr::new(self.as_str())
    }
}

#[cfg(any(target_os = "macos", test))]
impl AsRef<Path> for LimaVmName {
    fn as_ref(&self) -> &Path {
        Path::new(self.as_str())
    }
}

#[cfg(any(target_os = "macos", test))]
impl Borrow<str> for LimaVmName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

#[cfg(any(target_os = "macos", test))]
impl fmt::Display for LimaVmName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated Linux static hostname, including coop's prefix.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestHostname(String);

#[cfg(any(target_os = "linux", test))]
impl GuestHostname {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse(hostname: &str) -> anyhow::Result<Self> {
        let name = hostname
            .strip_prefix(DERIVED_NAME_PREFIX)
            .ok_or_else(|| anyhow::anyhow!("Guest hostname must start with 'coop-'"))?;
        let name = InstanceName::new(name)?;
        Ok(Self::from(&name))
    }
}

#[cfg(any(target_os = "linux", test))]
impl From<&InstanceName> for GuestHostname {
    fn from(name: &InstanceName) -> Self {
        Self(format!("{DERIVED_NAME_PREFIX}{name}"))
    }
}

#[cfg(any(target_os = "linux", test))]
impl fmt::Display for GuestHostname {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Normalize a workspace or repository basename into a validated public name.
/// Already-valid names are preserved exactly; a colliding name is shortened
/// only when its suffix is appended.
pub fn from_basename(basename: &str) -> Option<InstanceName> {
    from_basename_with_limit(basename, MAX_INSTANCE_NAME_LEN)
}

/// Apply a backend's smaller path budget to an automatically generated name.
pub(crate) fn from_basename_with_limit(basename: &str, max_len: usize) -> Option<InstanceName> {
    NameBuilder::normalized(basename.as_bytes(), max_len)?.into_instance_name()
}

/// Append a bounded collision suffix while keeping the result portable.
pub(crate) fn with_collision_suffix_with_limit(
    base: &InstanceName,
    number: u8,
    max_len: usize,
) -> Option<InstanceName> {
    let valid_base = ValidatedNameBytes::parse(base.as_str().as_bytes())?;
    NameBuilder::suffixed(valid_base, number, max_len)?.into_instance_name()
}

/// Fixed-capacity byte representation used before allocating an owned name.
/// This keeps the transformations directly checkable by Kani. Non-ASCII UTF-8
/// bytes all act as separators, just as their source chars did. While building,
/// the bytes may end in one hyphen; `finish` removes it.
struct NameBuilder {
    bytes: [u8; MAX_INSTANCE_NAME_LEN],
    len: usize,
}

impl NameBuilder {
    fn empty() -> Self {
        Self {
            bytes: [0; MAX_INSTANCE_NAME_LEN],
            len: 0,
        }
    }

    fn normalized(input: &[u8], max_len: usize) -> Option<Self> {
        let cap = max_len.min(MAX_INSTANCE_NAME_LEN);
        let mut out = Self::empty();
        for &byte in input {
            out.push_normalized(byte, cap);
            // Stop at the cap, even if `finish` later removes a separator.
            if out.len == cap {
                break;
            }
        }
        out.finish()
    }

    fn push_normalized(&mut self, byte: u8, max_len: usize) {
        if self.len >= max_len.min(MAX_INSTANCE_NAME_LEN) {
            return;
        }
        if byte.is_ascii_alphanumeric() {
            self.bytes[self.len] = byte;
            self.len += 1;
        } else if self.len != 0 && self.bytes[self.len - 1] != b'-' {
            self.bytes[self.len] = b'-';
            self.len += 1;
        }
    }

    fn finish(mut self) -> Option<Self> {
        if self.len != 0 && self.bytes[self.len - 1] == b'-' {
            self.len -= 1;
        }
        (self.len != 0).then_some(self)
    }

    fn suffixed(base: ValidatedNameBytes<'_>, number: u8, max_len: usize) -> Option<Self> {
        if !(2..=99).contains(&number) {
            return None;
        }
        let suffix_len = if number < 10 { 2 } else { 3 };
        let cap = max_len.min(MAX_INSTANCE_NAME_LEN);
        if cap <= suffix_len {
            return None;
        }
        let mut keep = base.as_bytes().len().min(cap - suffix_len);
        // Truncation can land on a separator. Drop it before appending `-N`.
        if base.as_bytes()[keep - 1] == b'-' {
            keep -= 1;
        }
        let mut out = Self::empty();
        out.bytes[..keep].copy_from_slice(&base.as_bytes()[..keep]);
        out.len = keep;
        out.bytes[out.len] = b'-';
        out.len += 1;
        if number >= 10 {
            out.bytes[out.len] = b'0' + number / 10;
            out.len += 1;
        }
        out.bytes[out.len] = b'0' + number % 10;
        out.len += 1;
        Some(out)
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    fn into_instance_name(self) -> Option<InstanceName> {
        let name = std::str::from_utf8(self.as_bytes()).ok()?;
        InstanceName::new(name).ok()
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    // The parser and builder proofs exercise production byte code. The
    // prefixing proof checks byte concatenation; unit tests cover the String
    // constructors. The step invariant covers arbitrary input by induction.

    /// Independent spelling of the hyphen-separated name language.
    fn exact_name_contract(bytes: &[u8], max_len: usize) -> bool {
        if bytes.is_empty() || bytes.len() > max_len {
            return false;
        }
        for (i, &byte) in bytes.iter().enumerate() {
            if byte == b'-' {
                if i == 0 || i + 1 == bytes.len() || bytes[i - 1] == b'-' {
                    return false;
                }
            } else if !byte.is_ascii_alphanumeric() {
                return false;
            }
        }
        true
    }

    #[kani::proof]
    #[kani::unwind(60)]
    fn portable_name_is_exact_and_preserved() {
        let bytes: [u8; MAX_INSTANCE_NAME_LEN] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        let input = &bytes[..len];
        let parsed = ValidatedNameBytes::parse(input);

        assert_eq!(
            parsed.is_some(),
            exact_name_contract(input, MAX_INSTANCE_NAME_LEN)
        );
        if let Some(name) = parsed {
            assert_eq!(name.as_bytes(), input);
        }
        let too_long: [u8; MAX_INSTANCE_NAME_LEN + 1] = kani::any();
        assert!(ValidatedNameBytes::parse(&too_long).is_none());
    }

    fn check_prefixed_name(name: ValidatedNameBytes<'_>) {
        let prefix = DERIVED_NAME_PREFIX.as_bytes();
        let len = prefix.len() + name.as_bytes().len();
        assert!(len <= MAX_GUEST_HOSTNAME_LEN);
        assert!(len <= MAX_LIMA_VM_NAME_LEN);
        let mut derived = [0u8; MAX_GUEST_HOSTNAME_LEN];
        derived[..prefix.len()].copy_from_slice(prefix);
        derived[prefix.len()..len].copy_from_slice(name.as_bytes());
        assert!(exact_name_contract(&derived[..len], MAX_GUEST_HOSTNAME_LEN));
    }

    #[kani::proof]
    #[kani::unwind(65)]
    fn prefixing_valid_name_preserves_grammar() {
        let bytes: [u8; MAX_INSTANCE_NAME_LEN] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        if let Some(name) = ValidatedNameBytes::parse(&bytes[..len]) {
            check_prefixed_name(name);
        }
    }

    // A provisional name may have one trailing hyphen; a finished name may not.
    fn provisional(bytes: &[u8]) -> bool {
        if bytes.len() > MAX_INSTANCE_NAME_LEN {
            return false;
        }
        for (i, &byte) in bytes.iter().enumerate() {
            if byte == b'-' {
                if i == 0 || bytes[i - 1] == b'-' {
                    return false;
                }
            } else if !byte.is_ascii_alphanumeric() {
                return false;
            }
        }
        true
    }

    #[kani::proof]
    #[kani::unwind(60)]
    fn normalization_step_and_finish_preserve_grammar() {
        assert!(provisional(NameBuilder::empty().as_bytes()));
        let bytes: [u8; MAX_INSTANCE_NAME_LEN] = kani::any();
        let len: usize = kani::any();
        let cap: usize = kani::any();
        kani::assume(cap <= MAX_INSTANCE_NAME_LEN);
        kani::assume(len <= cap);
        kani::assume(provisional(&bytes[..len]));
        let mut state = NameBuilder { bytes, len };
        state.push_normalized(kani::any(), cap);
        assert!(state.len <= cap);
        assert!(provisional(state.as_bytes()));
        if let Some(finished) = state.finish() {
            assert!(ValidatedNameBytes::parse(finished.as_bytes()).is_some());
        }
    }

    #[kani::proof]
    #[kani::unwind(60)]
    fn normalization_preserves_every_valid_bounded_name() {
        let bytes: [u8; MAX_INSTANCE_NAME_LEN] = kani::any();
        let len: usize = kani::any();
        let cap: usize = kani::any();
        kani::assume(cap <= MAX_INSTANCE_NAME_LEN);
        kani::assume(len <= cap);
        let input = &bytes[..len];
        if ValidatedNameBytes::parse(input).is_some() {
            let generated = NameBuilder::normalized(input, cap).unwrap();
            assert_eq!(generated.as_bytes(), input);
        }
    }

    #[kani::proof]
    #[kani::unwind(60)]
    fn every_bounded_collision_suffix_is_portable() {
        let bytes: [u8; MAX_INSTANCE_NAME_LEN] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= MAX_INSTANCE_NAME_LEN);
        let number: u8 = kani::any();
        kani::assume((2..=99).contains(&number));
        let cap: usize = kani::any();
        let suffix_len = if number <= 9 { 2 } else { 3 };
        kani::assume((suffix_len + 1..=MAX_INSTANCE_NAME_LEN).contains(&cap));
        if let Some(base) = ValidatedNameBytes::parse(&bytes[..len]) {
            let generated = NameBuilder::suffixed(base, number, cap).unwrap();
            let output = generated.as_bytes();
            assert!(ValidatedNameBytes::parse(output).is_some());
            assert!(output.len() <= cap);
            // Check spelling separately from validity: keep as much base as
            // possible, then decode the suffix back to the requested number.
            let digits = if number <= 9 { 1 } else { 2 };
            let cap = base.as_bytes().len().min(cap - 1 - digits);
            let preserved = if base.as_bytes()[cap - 1] == b'-' {
                cap - 1
            } else {
                cap
            };
            assert_eq!(output.len(), preserved + 1 + digits);
            assert_eq!(&output[..preserved], &base.as_bytes()[..preserved]);
            assert_eq!(output[preserved], b'-');
            let mut parsed_number = 0u16;
            for &digit in &output[preserved + 1..] {
                assert!(digit.is_ascii_digit());
                parsed_number = parsed_number * 10 + u16::from(digit - b'0');
            }
            assert_eq!(parsed_number, u16::from(number));
        }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    // ── Instance name validation ──────────────────────────────

    #[test]
    fn validate_name_accepts_valid() {
        for name in ["foo", "my-project", "test-vm", "Dev-Box-01", "a", "A", "0"] {
            validate_instance_name(name).unwrap();
        }
    }

    #[test]
    fn validate_name_rejects_leading_hyphen() {
        for name in ["--all", "-vm", "-"] {
            let err = InstanceName::new(name).unwrap_err().to_string();
            assert!(err.contains("must not start with '-'"), "{err}");
        }
    }

    #[test]
    fn validate_name_rejects_nonportable_separators() {
        for name in ["_vm", "test_vm", "_", "vm-_one", "vm_-one"] {
            let err = InstanceName::new(name).unwrap_err().to_string();
            assert!(err.contains("invalid character '_'"), "{err}");
        }
        for (name, expected) in [
            ("vm-", "must not end with '-'"),
            ("vm--one", "adjacent '-' characters"),
            ("vm--", "must not end with '-'"),
        ] {
            let err = InstanceName::new(name).unwrap_err().to_string();
            assert!(err.contains(expected), "{name:?}: {err}");
        }
    }

    #[test]
    fn validate_name_rejects_empty() {
        let err = validate_instance_name("").unwrap_err();
        assert!(err.to_string().contains("must not be empty"));
    }

    #[test]
    fn validate_name_rejects_path_traversal() {
        let err = validate_instance_name("../../../tmp/evil").unwrap_err();
        assert!(err.to_string().contains("invalid character"));
    }

    #[test]
    fn validate_name_rejects_spaces_and_special_chars() {
        for name in ["has space", "semi;colon", "new\nline", "sl/ash", "d.ot"] {
            let err = validate_instance_name(name).unwrap_err();
            assert!(
                err.to_string().contains("invalid character"),
                "expected rejection for {name:?}"
            );
        }
    }

    #[test]
    fn validate_name_path_like_suggests_workspace() {
        for name in [
            "/Users/example/projects/foo",
            "~/projects/foo",
            "./relative",
            "~",
        ] {
            let err = validate_instance_name(name).unwrap_err().to_string();
            assert!(
                err.contains("invalid character"),
                "expected base rejection for {name:?}, got: {err}"
            );
            assert!(
                err.contains("coop up <PATH>"),
                "expected coop up hint for {name:?}, got: {err}"
            );
        }
    }

    #[test]
    fn validate_name_non_path_omits_workspace_hint() {
        for name in ["has space", "semi;colon", "d.ot"] {
            let err = validate_instance_name(name).unwrap_err().to_string();
            assert!(
                err.contains("invalid character"),
                "expected rejection for {name:?}, got: {err}"
            );
            assert!(
                !err.contains("coop up <PATH>"),
                "did not expect path hint for {name:?}, got: {err}"
            );
        }
    }

    #[test]
    fn validate_name_rejects_too_long() {
        let long = "a".repeat(59);
        let err = validate_instance_name(&long).unwrap_err();
        assert!(err.to_string().contains("too long"));
        let invalid_and_long = format!("{}-", "a".repeat(58));
        let err = validate_instance_name(&invalid_and_long)
            .unwrap_err()
            .to_string();
        assert!(err.contains("too long"), "{err}");
    }

    #[test]
    fn validate_name_accepts_max_length() {
        let max = "a".repeat(58);
        validate_instance_name(&max).unwrap();
    }

    #[test]
    fn validate_name_reports_invalid_character_at_max_length() {
        let invalid = format!("{}_", "a".repeat(57));
        let err = validate_instance_name(&invalid).unwrap_err().to_string();
        assert!(err.contains("invalid character '_'"), "{err}");
    }

    #[test]
    fn validate_name_reports_unicode_character() {
        let err = InstanceName::new("vm-🦀").unwrap_err().to_string();
        assert!(err.contains("invalid character '🦀'"), "{err}");
    }

    // ── InstanceName ──────────────────────────────────────────

    #[test]
    fn instance_name_roundtrip_serde() {
        let name = InstanceName::new("my-vm").unwrap();
        let json = serde_json::to_string(&name).unwrap();
        assert_eq!(json, r#""my-vm""#);
        let loaded: InstanceName = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, name);
    }

    #[test]
    fn instance_name_rejects_invalid_on_deserialize() {
        for json in [r#""../evil""#, r#""--all""#, r#""test_vm""#] {
            assert!(serde_json::from_str::<InstanceName>(json).is_err());
        }
    }

    #[test]
    fn instance_name_compares_to_str() {
        let name = InstanceName::new("foo").unwrap();
        assert!(name == *"foo");
        assert!(name != *"bar");
    }

    #[test]
    fn valid_name_is_preserved_through_owned_and_derived_types() {
        let original = "Dev-Box-01";
        let borrowed = ValidatedNameBytes::parse(original.as_bytes()).unwrap();
        assert_eq!(borrowed.as_bytes(), original.as_bytes());
        let owned = InstanceName::new(original).unwrap();
        assert_eq!(owned.as_str(), original);
        assert_eq!(from_basename(original).unwrap(), owned);
        let longest = "a".repeat(58);
        assert_eq!(from_basename(&longest).unwrap().as_str(), longest);
        assert_eq!(LimaVmName::from(&owned).as_str(), "coop-Dev-Box-01");
        assert_eq!(LimaVmName::from(&owned).to_string(), "coop-Dev-Box-01");
        assert_eq!(GuestHostname::from(&owned).as_str(), "coop-Dev-Box-01");
    }

    #[test]
    fn normalization_and_suffix_preserve_portability() {
        let normalized = from_basename("--_a..b__c-").unwrap();
        assert_eq!(normalized.as_str(), "a-b-c");
        assert_eq!(from_basename("🦀a🦀b").unwrap().as_str(), "a-b");
        assert!(from_basename("🦀🦀").is_none());
        let longest = from_basename(&"a".repeat(100)).unwrap();
        assert_eq!(longest.as_str().len(), 58);
        assert_eq!(GuestHostname::from(&longest).as_str().len(), 63);
        let suffix = with_collision_suffix_with_limit(&longest, 99, 58).unwrap();
        assert_eq!(suffix.as_str().len(), 58);
        assert_eq!(suffix.as_str(), format!("{}-99", "a".repeat(55)));
        for (number, preserved) in [(2, 56), (9, 56), (10, 55), (23, 55)] {
            let suffix = with_collision_suffix_with_limit(&longest, number, 58).unwrap();
            assert_eq!(
                suffix.as_str(),
                format!("{}-{number}", "a".repeat(preserved))
            );
        }
        assert!(with_collision_suffix_with_limit(&longest, 1, 58).is_none());
        assert!(with_collision_suffix_with_limit(&longest, 100, 58).is_none());
        let split_at_hyphen = InstanceName::new(&format!("{}-xyz", "a".repeat(54))).unwrap();
        assert_eq!(
            with_collision_suffix_with_limit(&split_at_hyphen, 99, 58)
                .unwrap()
                .as_str(),
            format!("{}-99", "a".repeat(54))
        );
    }

    #[test]
    fn smaller_path_budgets_keep_names_portable() {
        assert!(from_basename_with_limit("abc", 0).is_none());
        assert_eq!(from_basename_with_limit("abc", 2).unwrap().as_str(), "ab");
        assert_eq!(from_basename_with_limit("ab-cd", 3).unwrap().as_str(), "ab");
        assert_eq!(
            from_basename_with_limit("ab-cd", 4).unwrap().as_str(),
            "ab-c"
        );

        let base = InstanceName::new(&format!("{}-xy", "a".repeat(55))).unwrap();
        assert_eq!(
            from_basename_with_limit(base.as_str(), 56)
                .unwrap()
                .as_str(),
            "a".repeat(55)
        );
        assert_eq!(
            with_collision_suffix_with_limit(&base, 2, 56)
                .unwrap()
                .as_str(),
            format!("{}-2", "a".repeat(54))
        );
        assert_eq!(
            with_collision_suffix_with_limit(&base, 10, 56)
                .unwrap()
                .as_str(),
            format!("{}-10", "a".repeat(53))
        );
        assert!(with_collision_suffix_with_limit(&base, 2, 2).is_none());
    }

    #[test]
    fn internal_guest_hostname_rejects_nonportable_values() {
        for invalid in ["coop-", "coop-_vm", "coop-vm--one", "other-vm"] {
            assert!(GuestHostname::parse(invalid).is_err(), "accepted {invalid}");
        }
        assert_eq!(
            GuestHostname::parse("coop-Dev-Box-01").unwrap().as_str(),
            "coop-Dev-Box-01"
        );
    }
}
