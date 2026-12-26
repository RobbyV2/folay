use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

/// Declared ownership, mode, and ACL policy for a placed file.
/// Does not apply to links, where the file belongs to its source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "AccessText")]
pub enum Access {
    #[default]
    Inherit,
    Private,
    Custom(AccessSpec),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessSpec {
    pub mode: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub acl: Vec<AclEntry>,
}

/// Who an ACL entry applies to. `Other` and `Mask` carry no name by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AclSubject {
    User(String),
    Group(String),
    Other,
    Mask,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclEntry {
    pub subject: AclSubject,
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl Access {
    pub fn is_inherit(&self) -> bool {
        matches!(self, Self::Inherit)
    }

    pub fn is_private(&self) -> bool {
        matches!(self, Self::Private)
    }
}

#[derive(Deserialize)]
#[serde(untagged, expecting = "\"inherit\", \"private\", or a table with mode, owner, group and acl")]
enum AccessText {
    Named(String),
    Table(AccessTable),
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AccessTable {
    mode: Option<String>,
    owner: Option<String>,
    group: Option<String>,
    acl: Vec<String>,
}

impl TryFrom<AccessText> for Access {
    type Error = anyhow::Error;

    fn try_from(text: AccessText) -> Result<Self> {
        match text {
            AccessText::Named(name) => match name.as_str() {
                "inherit" => Ok(Self::Inherit),
                "private" => Ok(Self::Private),
                other => bail!("unknown access {other:?}: use \"inherit\", \"private\", or a table"),
            },
            AccessText::Table(table) => {
                let mode = table.mode.as_deref().map(parse_mode).transpose()?;
                if let Some(owner) = &table.owner {
                    ensure_name("owner", owner)?;
                }
                if let Some(group) = &table.group {
                    ensure_name("group", group)?;
                }
                let acl = table.acl.iter().map(|entry| parse_acl(entry)).collect::<Result<Vec<_>>>()?;
                Ok(Self::Custom(AccessSpec { mode, owner: table.owner, group: table.group, acl }))
            }
        }
    }
}

fn parse_mode(text: &str) -> Result<u32> {
    let trimmed = text.strip_prefix("0o").unwrap_or(text);
    let value = u32::from_str_radix(trimmed, 8).with_context(|| format!("invalid octal mode {text:?}"))?;
    ensure!(value <= 0o7777, "mode {value:o} is out of range (0000..=7777)");
    Ok(value)
}

fn ensure_name(field: &str, name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "{field} name cannot be empty");
    ensure!(!name.chars().all(|c| c.is_ascii_digit()), "{field} {name:?} must be a name, never a numeric id");
    ensure!(
        !name.starts_with('-') && !name.chars().any(|c| c.is_whitespace() || matches!(c, ',' | ':' | '/' | '\\')),
        "{field} {name:?} contains invalid characters"
    );
    Ok(())
}

/// Parses `"user:ci:r"`, `"group:dev:rw"`, `"other::r"`, or `"mask::rw"`.
pub fn parse_acl(text: &str) -> Result<AclEntry> {
    let mut parts = text.split(':');
    let kind_str = parts.next().context("empty ACL entry")?;
    let name = parts.next().with_context(|| format!("ACL {text:?}: expected kind:name:perms"))?;
    let perms = parts.next().with_context(|| format!("ACL {text:?}: expected kind:name:perms"))?;
    ensure!(parts.next().is_none(), "ACL {text:?}: too many `:` parts");
    let subject = match kind_str {
        "user" | "u" => {
            ensure_name(kind_str, name)?;
            AclSubject::User(name.to_owned())
        }
        "group" | "g" => {
            ensure_name(kind_str, name)?;
            AclSubject::Group(name.to_owned())
        }
        "other" | "o" => {
            ensure!(name.is_empty(), "ACL {text:?}: {kind_str} takes no name");
            AclSubject::Other
        }
        "mask" | "m" => {
            ensure!(name.is_empty(), "ACL {text:?}: {kind_str} takes no name");
            AclSubject::Mask
        }
        other => bail!("ACL {text:?}: unknown entry kind {other:?}"),
    };
    ensure!(!perms.is_empty(), "ACL {text:?}: permissions cannot be empty (use r, w, x or -)");
    let (mut read, mut write, mut execute) = (false, false, false);
    for ch in perms.chars() {
        match ch {
            'r' => read = true,
            'w' => write = true,
            'x' => execute = true,
            '-' => {}
            other => bail!("ACL {text:?}: unknown permission {other:?}"),
        }
    }
    Ok(AclEntry { subject, read, write, execute })
}

#[cfg(target_os = "linux")]
impl AclEntry {
    fn posix_spec(&self) -> String {
        let (kind, name) = match &self.subject {
            AclSubject::User(name) => ("u", name.as_str()),
            AclSubject::Group(name) => ("g", name.as_str()),
            AclSubject::Other => ("o", ""),
            AclSubject::Mask => ("m", ""),
        };
        let perms = format!(
            "{}{}{}",
            if self.read { 'r' } else { '-' },
            if self.write { 'w' } else { '-' },
            if self.execute { 'x' } else { '-' }
        );
        format!("{kind}:{name}:{perms}")
    }
}

/// Applies declared `access` to `path`. Refuses symlinks so permissions never reach outside the project.
/// Never elevates privileges; OS refusals are returned as errors.
pub fn apply(path: &Path, access: &Access) -> Result<()> {
    if access.is_inherit() {
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(path).with_context(|| format!("cannot inspect {}", path.display()))?;
    if meta.is_symlink() {
        return Ok(());
    }
    match access {
        Access::Inherit => Ok(()),
        Access::Private => apply_private(path),
        Access::Custom(spec) => apply_custom(path, spec),
    }
}

#[cfg(unix)]
fn apply_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(path)?;
    let mut perms = meta.permissions();
    let current = perms.mode() & 0o7777;
    let exec = current & 0o100;
    let wanted = if meta.is_dir() { 0o700 } else { 0o600 | exec };
    if current != wanted {
        perms.set_mode(wanted);
        std::fs::set_permissions(path, perms).with_context(|| format!("cannot restrict {}", path.display()))?;
    }
    Ok(())
}

#[cfg(unix)]
fn apply_custom(path: &Path, spec: &AccessSpec) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let meta = std::fs::symlink_metadata(path)?;
    let uid = spec
        .owner
        .as_deref()
        .map(|name| uzers::get_user_by_name(name).map(|u| u.uid()).with_context(|| format!("unknown user {name:?}")))
        .transpose()?;
    let gid = spec
        .group
        .as_deref()
        .map(|name| uzers::get_group_by_name(name).map(|g| g.gid()).with_context(|| format!("unknown group {name:?}")))
        .transpose()?;
    // Ownership changes first, since chown clears setuid/setgid bits on Unix.
    let need_chown = uid.is_some_and(|u| u != meta.uid()) || gid.is_some_and(|g| g != meta.gid());
    if need_chown {
        std::os::unix::fs::chown(path, uid, gid)
            .with_context(|| format!("cannot change ownership of {}", path.display()))?;
    }
    // Clear stale extended ACLs BEFORE setting mode so `setfacl -b` never resets group bits below `spec.mode`.
    if spec.acl.is_empty() {
        apply_unix_acl(path, &spec.acl)?;
    }
    if let Some(mode) = spec.mode {
        let mut perms = std::fs::symlink_metadata(path)?.permissions();
        if (perms.mode() & 0o7777) != mode {
            perms.set_mode(mode);
            std::fs::set_permissions(path, perms).with_context(|| format!("cannot set mode on {}", path.display()))?;
        }
    }
    if !spec.acl.is_empty() {
        apply_unix_acl(path, &spec.acl)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn apply_unix_acl(path: &Path, entries: &[AclEntry]) -> Result<()> {
    use std::process::Command;
    // Always clear stale extended ACLs when a custom `access` table is applied so removed ACL entries do not linger.
    let clear = Command::new("setfacl").args(["-b", "--"]).arg(path).output();
    if entries.is_empty() {
        // Ignore missing `setfacl` or unsupported filesystems when no ACL entries were requested.
        return Ok(());
    }
    let clear = clear.context("cannot run setfacl to clear stale ACL")?;
    ensure!(
        clear.status.success(),
        "setfacl -b failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&clear.stderr).trim()
    );
    let spec: Vec<String> = entries.iter().map(AclEntry::posix_spec).collect();
    let output = Command::new("setfacl")
        .arg("-m")
        .arg(spec.join(","))
        .arg("--")
        .arg(path)
        .output()
        .context("cannot run setfacl to apply ACL")?;
    ensure!(
        output.status.success(),
        "setfacl failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn apply_unix_acl(path: &Path, entries: &[AclEntry]) -> Result<()> {
    use std::process::Command;
    // macOS `chmod +a` does not accept `--`; prefix relative paths with `./` so leading `-` is never a flag.
    let safe_path = if path.is_absolute() { path.to_owned() } else { Path::new(".").join(path) };
    // Clear existing ACL entries first so repeated runs and removed entries remain idempotent.
    let _ = Command::new("chmod").arg("-N").arg(&safe_path).output();
    for entry in entries {
        let (kind, name) = match &entry.subject {
            AclSubject::User(name) => ("user", name.as_str()),
            AclSubject::Group(name) => ("group", name.as_str()),
            AclSubject::Other | AclSubject::Mask => continue,
        };
        let mut perms = Vec::new();
        if entry.read {
            perms.push("read");
        }
        if entry.write {
            perms.push("write");
        }
        if entry.execute {
            perms.push("execute");
        }
        if perms.is_empty() {
            continue;
        }
        let rule = format!("{kind}:{name} allow {}", perms.join(","));
        let output = Command::new("chmod")
            .args(["+a", &rule])
            .arg(&safe_path)
            .output()
            .context("cannot run chmod to apply ACL")?;
        ensure!(
            output.status.success(),
            "chmod +a failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn apply_unix_acl(path: &Path, _: &[AclEntry]) -> Result<()> {
    bail!("ACLs are not supported on this platform for {}", path.display())
}

#[cfg(windows)]
fn windows_user() -> Result<String> {
    let user = std::env::var("USERNAME").context("USERNAME is not set")?;
    Ok(match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    })
}

#[cfg(windows)]
fn run_icacls(path: &Path, args: &[&str]) -> Result<()> {
    use std::process::Command;
    let output = Command::new("icacls").arg(path).args(args).output().context("cannot run icacls")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        bail!("icacls failed on {}: {detail}", path.display());
    }
    Ok(())
}

#[cfg(windows)]
fn apply_private(path: &Path) -> Result<()> {
    let grant = format!("{}:F", windows_user()?);
    run_icacls(path, &["/inheritance:r", "/grant:r", &grant])
}

#[cfg(windows)]
fn apply_custom(path: &Path, spec: &AccessSpec) -> Result<()> {
    if let Some(mode) = spec.mode
        && mode.trailing_zeros() >= 6
    {
        apply_private(path)?;
    }
    if let Some(owner) = &spec.owner {
        run_icacls(path, &["/setowner", owner])?;
    }
    for entry in &spec.acl {
        let name = match &entry.subject {
            AclSubject::User(name) | AclSubject::Group(name) => name.as_str(),
            AclSubject::Other | AclSubject::Mask => continue,
        };
        let perm = match (entry.read, entry.write, entry.execute) {
            (true, true, true) => "F",
            (true, true, false) => "M",
            (true, false, false) => "R",
            (false, true, _) => "W",
            (_, false, true) => "RX",
            (false, false, false) => continue,
        };
        let grant = format!("{name}:{perm}");
        run_icacls(path, &["/grant:r", &grant])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_access_and_rejects_numeric_ids_and_decimal_modes() {
        #[derive(Deserialize)]
        struct Wrap {
            access: Access,
        }
        let a: Wrap = toml_edit::de::from_str("access = \"private\"\n").unwrap();
        assert_eq!(a.access, Access::Private);
        let b: Wrap =
            toml_edit::de::from_str("[access]\nmode = \"0750\"\ngroup = \"dev\"\nacl = [\"user:ci:r\"]\n").unwrap();
        assert!(matches!(b.access, Access::Custom(AccessSpec { mode: Some(0o750), .. })));
        assert!(toml_edit::de::from_str::<Wrap>("[access]\nmode = 600\n").is_err());
        assert!(toml_edit::de::from_str::<Wrap>("[access]\nowner = \"1000\"\n").is_err());
        assert!(toml_edit::de::from_str::<Wrap>("[access]\nacl = [\"user:1000:rw\"]\n").is_err());
        assert!(toml_edit::de::from_str::<Wrap>("[access]\nacl = [\"user:-bad:r\"]\n").is_err());
        assert!(toml_edit::de::from_str::<Wrap>("[access]\nmode = \"9999\"\n").is_err());
    }
}
