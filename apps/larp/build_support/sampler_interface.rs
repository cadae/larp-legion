//! Emit or stage the fallback binding interface for replacement shaders and
//! publish each replacement's DXIL variants and `.interface` file as one
//! crash-recoverable transaction.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

const OPT_IN: &str = "// larp: generate sampler interface";
const HEADER: &str = "# Generated from the replacement's HLSL sampler declarations.\n";

fn from_source(source: &str) -> Result<Option<String>, String> {
    if !source.lines().any(|line| line.trim() == OPT_IN) {
        return Ok(None);
    }
    let mut samplers = Vec::new();
    for (line_index, line) in source.lines().enumerate() {
        let line = line.trim();
        let kind = line.split_ascii_whitespace().next();
        if !matches!(kind, Some("SamplerState" | "SamplerComparisonState")) {
            continue;
        }
        let bad = || {
            format!(
                "line {}: expected an s-register in space0 and four sampler words",
                line_index + 1
            )
        };
        let (declaration, words) = line.split_once("//").ok_or_else(bad)?;
        let (_, binding) = declaration.split_once(": register(s").ok_or_else(bad)?;
        let slot = binding
            .trim_end()
            .strip_suffix(", space0);")
            .and_then(|slot| slot.parse::<usize>().ok())
            .ok_or_else(bad)?;
        let words = words
            .split(',')
            .map(|word| {
                let word = word.trim();
                u32::from_str_radix(word.strip_prefix("0x").unwrap_or(word), 16)
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| bad())?;
        let [a, b, c, d] = words.try_into().map_err(|_| bad())?;
        samplers.push((slot, [a, b, c, d], kind == Some("SamplerComparisonState")));
    }
    if samplers.is_empty() {
        return Err("no static sampler declarations found".into());
    }
    samplers.sort_unstable_by_key(|&(slot, _, _)| slot);
    let mut output = HEADER.to_owned();
    for (expected, (slot, [a, b, c, d], compare)) in samplers.into_iter().enumerate() {
        if slot != expected {
            return Err(format!(
                "static sampler registers must be consecutive and unique: expected s{expected}, got s{slot}"
            ));
        }
        let suffix = if compare { " compare" } else { "" };
        writeln!(
            output,
            "sampler {slot} {a:08x} {b:08x} {c:08x} {d:08x}{suffix}"
        )
        .unwrap();
    }
    Ok(Some(output))
}

/// Staged update for a replacement's `.interface` file (either generated from
/// HLSL sampler declarations or copied from a handwritten `.interface`), held
/// back until all DXC variants of that shader succeed.
#[derive(Debug)]
pub enum Staged {
    Unchanged { out: PathBuf },
    Write { part: PathBuf, out: PathBuf },
    Remove { out: PathBuf },
}

impl Staged {
    fn out_path(&self) -> &Path {
        match self {
            Self::Unchanged { out } | Self::Write { out, .. } | Self::Remove { out } => out,
        }
    }

    fn discard(&self) {
        if let Self::Write { part, .. } = self {
            let _ = std::fs::remove_file(part);
        }
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn backup_path(path: &Path) -> PathBuf {
    append_suffix(path, ".prev")
}

fn created_marker(path: &Path) -> PathBuf {
    append_suffix(path, ".new")
}

fn commit_marker(interface_out: &Path) -> PathBuf {
    interface_out.with_extension("publish.commit")
}

/// Recover a replacement shader's complete output set (all DXIL variants plus
/// its `.interface`) as one unit after an interrupted publish:
/// - If `<name>.publish.commit` exists, all live outputs already hold the
///   committed set: remove any remaining `.prev`/`.new` sidecars, then remove
///   the commit marker only once every sidecar is gone.
/// - Otherwise, if any `.prev` or `.new` sidecar exists, the prior publish
///   never committed: restore every `.prev` backup back to its destination
///   (never discarding backups while the set is incomplete) and remove any
///   uncommitted brand-new outputs marked by `.new`.
pub fn recover_outputs(outputs: &[&Path], interface_out: &Path) -> Result<(), String> {
    recover_outputs_with(
        outputs,
        interface_out,
        |from, to| std::fs::rename(from, to),
        |path| std::fs::remove_file(path),
    )
}

fn recover_outputs_with<R, D>(
    outputs: &[&Path],
    interface_out: &Path,
    mut rename: R,
    mut remove_file: D,
) -> Result<(), String>
where
    R: FnMut(&Path, &Path) -> io::Result<()>,
    D: FnMut(&Path) -> io::Result<()>,
{
    let marker = commit_marker(interface_out);
    if marker.exists() {
        let mut errors = Vec::new();
        for &dest in outputs {
            for sidecar in [backup_path(dest), created_marker(dest)] {
                if sidecar.exists()
                    && let Err(err) = remove_file(&sidecar)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    errors.push(format!("{}: {err}", sidecar.display()));
                }
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        if let Err(err) = remove_file(&marker)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(format!("{}: {err}", marker.display()));
        }
        return Ok(());
    }

    let mut errors = Vec::new();
    for &dest in outputs {
        let bak = backup_path(dest);
        if bak.exists() {
            if let Err(err) = rename(&bak, dest) {
                errors.push(format!("{}: {err}", dest.display()));
            }
            continue;
        }
        let created = created_marker(dest);
        if created.exists() {
            if let Err(err) = remove_file(dest)
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!("{}: {err}", dest.display()));
                continue;
            }
            if let Err(err) = remove_file(&created)
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!("{}: {err}", created.display()));
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(())
}

enum PublishOp<'a> {
    Replace { part: &'a Path, dest: &'a Path },
    Remove { dest: &'a Path },
}

struct Committed<'a> {
    dest: &'a Path,
    backup: Option<PathBuf>,
    created: Option<PathBuf>,
    removed_only: bool,
}

fn rollback(
    committed: Vec<Committed<'_>>,
    variants: &[(PathBuf, PathBuf)],
    interface: &Staged,
    mut error: String,
) -> String {
    for entry in committed.into_iter().rev() {
        if let Some(bak) = entry.backup {
            if let Err(err) = std::fs::rename(&bak, entry.dest) {
                let _ = write!(error, "; rollback {} failed: {err}", entry.dest.display());
            }
        } else if !entry.removed_only {
            match std::fs::remove_file(entry.dest) {
                Ok(()) => {
                    if let Some(created) = entry.created {
                        let _ = std::fs::remove_file(&created);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    if let Some(created) = entry.created {
                        let _ = std::fs::remove_file(&created);
                    }
                }
                Err(err) => {
                    let _ = write!(error, "; rollback {} failed: {err}", entry.dest.display());
                }
            }
        }
    }
    for (part, _) in variants {
        let _ = std::fs::remove_file(part);
    }
    interface.discard();
    error
}

pub fn stage(source_path: &Path, source: &str, out_path: &Path) -> Result<Staged, String> {
    let generated = from_source(source)?;
    let handwritten = source_path.with_extension("interface");
    if handwritten.is_file() {
        if generated.is_some() {
            return Err("both a handwritten and a generated .interface were requested".into());
        }
        let bytes = std::fs::read(&handwritten).map_err(|e| format!("{}: {e}", handwritten.display()))?;
        let old = match std::fs::read(out_path) {
            Ok(existing) => Some(existing),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.to_string()),
        };
        if old.as_deref() == Some(bytes.as_slice()) {
            return Ok(Staged::Unchanged { out: out_path.to_path_buf() });
        }
        let part = out_path.with_extension("interface.part");
        std::fs::write(&part, bytes).map_err(|e| format!("{}: {e}", part.display()))?;
        return Ok(Staged::Write { part, out: out_path.to_path_buf() });
    }
    let old = match std::fs::read_to_string(out_path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.to_string()),
    };
    if let Some(interface) = generated {
        if old.as_ref() == Some(&interface) {
            return Ok(Staged::Unchanged { out: out_path.to_path_buf() });
        }
        let part = out_path.with_extension("interface.part");
        std::fs::write(&part, interface).map_err(|e| format!("{}: {e}", part.display()))?;
        Ok(Staged::Write { part, out: out_path.to_path_buf() })
    } else if old.is_some_and(|text| text.starts_with(HEADER)) {
        Ok(Staged::Remove { out: out_path.to_path_buf() })
    } else {
        Ok(Staged::Unchanged { out: out_path.to_path_buf() })
    }
}

/// Publish all staged DXIL variants and the staged interface transactionally
/// when every variant compile succeeded; otherwise discard staged `.part`
/// files and leave all previously published outputs untouched. Before touching
/// outputs, any interrupted prior publish across the set is recovered as a
/// unit. If any rename or removal fails mid-publish, earlier replacements are
/// rolled back from their `.prev` backups (or removed if brand-new).
pub fn finalize_replacement(
    variants: &[(PathBuf, PathBuf)],
    interface: Staged,
    compiled_ok: bool,
) -> Result<(), String> {
    finalize_replacement_with(variants, interface, compiled_ok, |from, to| std::fs::rename(from, to))
}

fn finalize_replacement_with<F>(
    variants: &[(PathBuf, PathBuf)],
    interface: Staged,
    compiled_ok: bool,
    mut rename: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let interface_out = interface.out_path();
    let outputs: Vec<&Path> = variants
        .iter()
        .map(|(_, dest)| dest.as_path())
        .chain(std::iter::once(interface_out))
        .collect();
    if let Err(e) = recover_outputs(&outputs, interface_out) {
        for (part, _) in variants {
            let _ = std::fs::remove_file(part);
        }
        interface.discard();
        return Err(e);
    }
    if !compiled_ok {
        for (part, _) in variants {
            let _ = std::fs::remove_file(part);
        }
        interface.discard();
        return Ok(());
    }
    let mut ops: Vec<PublishOp<'_>> = variants
        .iter()
        .map(|(part, dest)| PublishOp::Replace { part, dest })
        .collect();
    match &interface {
        Staged::Unchanged { .. } => {}
        Staged::Write { part, out } => ops.push(PublishOp::Replace { part, dest: out }),
        Staged::Remove { out } => ops.push(PublishOp::Remove { dest: out }),
    }
    if ops.is_empty() {
        return Ok(());
    }
    let mut committed: Vec<Committed<'_>> = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            PublishOp::Replace { part, dest } => {
                let bak = backup_path(dest);
                let backup = match rename(dest, &bak) {
                    Ok(()) => Some(bak),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                    Err(err) => {
                        return Err(rollback(
                            committed,
                            variants,
                            &interface,
                            format!("{}: {err}", dest.display()),
                        ));
                    }
                };
                let created = if backup.is_none() {
                    let marker = created_marker(dest);
                    if let Err(err) = std::fs::write(&marker, b"") {
                        return Err(rollback(
                            committed,
                            variants,
                            &interface,
                            format!("{}: {err}", marker.display()),
                        ));
                    }
                    Some(marker)
                } else {
                    None
                };
                if let Err(err) = rename(part, dest) {
                    let mut msg = format!("{}: {err}", dest.display());
                    if let Some(bak) = backup {
                        if let Err(restore_err) = std::fs::rename(&bak, dest) {
                            let _ = write!(msg, "; rollback {} failed: {restore_err}", dest.display());
                        }
                    } else if let Some(created) = created {
                        let _ = std::fs::remove_file(&created);
                    }
                    return Err(rollback(committed, variants, &interface, msg));
                }
                committed.push(Committed { dest, backup, created, removed_only: false });
            }
            PublishOp::Remove { dest } => {
                let bak = backup_path(dest);
                match rename(dest, &bak) {
                    Ok(()) => committed.push(Committed {
                        dest,
                        backup: Some(bak),
                        created: None,
                        removed_only: true,
                    }),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(rollback(
                            committed,
                            variants,
                            &interface,
                            format!("{}: {err}", dest.display()),
                        ));
                    }
                }
            }
        }
    }
    let marker = commit_marker(interface_out);
    if let Err(err) = std::fs::write(&marker, b"") {
        let _ = std::fs::remove_file(&marker);
        return Err(rollback(
            committed,
            variants,
            &interface,
            format!("{}: {err}", marker.display()),
        ));
    }
    let mut cleanup_errors = Vec::new();
    for entry in committed {
        if let Some(bak) = entry.backup
            && let Err(err) = std::fs::remove_file(&bak)
            && err.kind() != io::ErrorKind::NotFound
        {
            cleanup_errors.push(format!("{}: {err}", bak.display()));
        }
        if let Some(created) = entry.created
            && let Err(err) = std::fs::remove_file(&created)
            && err.kind() != io::ErrorKind::NotFound
        {
            cleanup_errors.push(format!("{}: {err}", created.display()));
        }
    }
    if !cleanup_errors.is_empty() {
        return Err(cleanup_errors.join("; "));
    }
    if let Err(err) = std::fs::remove_file(&marker)
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(format!("{}: {err}", marker.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scratch(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "larp-sampler-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn interface_follows_register_order_and_sampler_type() {
        let source = format!(
            "{OPT_IN}\nSamplerComparisonState cmp : register(s1, space0); // 0x3092, 0x00c00000, 0x18500000, 0\n\
             SamplerState regular : register(s0, space0); // 0x92, 0x00c00000, 0x14000000, 0"
        );
        assert_eq!(
            from_source(&source).unwrap().unwrap(),
            format!(
                "{HEADER}sampler 0 00000092 00c00000 14000000 00000000\nsampler 1 00003092 00c00000 18500000 00000000 compare\n"
            )
        );
    }

    #[test]
    fn refuses_incomplete_or_ambiguous_bindings() {
        for declarations in [
            "SamplerState first : register(s0, space0); // 0, 0, 0",
            "SamplerState first : register(s0, space1); // 0, 0, 0, 0",
            "SamplerState first : register(s1, space0); // 0, 0, 0, 0",
            "SamplerState first : register(s0, space0); // 0, 0, 0, 0\nSamplerState second : register(s0, space0); // 0, 0, 0, 0",
        ] {
            assert!(
                from_source(&format!("{OPT_IN}\n{declarations}")).is_err(),
                "{declarations}"
            );
        }
        assert_eq!(
            from_source("SamplerState dynamic_sampler : register(s1, space0);").unwrap(),
            None
        );
    }

    #[test]
    fn publish_failure_rolls_back_dxil_and_interface_atomically() {
        let root = test_scratch("rollback");
        let src_dir = root.join("src");
        let out_dir = root.join("out");
        let wide_dir = out_dir.join("heap-2097152");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&wide_dir).unwrap();

        let source = src_dir.join("water.compute.hlsl");
        let out_iface = out_dir.join("water.compute.interface");
        let out_std = out_dir.join("water.compute.dxil");
        let out_wide = wide_dir.join("water.compute.dxil");
        let part_std = out_std.with_extension("dxil.part");
        let part_wide = out_wide.with_extension("dxil.part");
        let part_iface = out_iface.with_extension("interface.part");

        let old_src = format!(
            "{OPT_IN}\nSamplerState s0 : register(s0, space0); // 0x92, 0x00c00000, 0x14000000, 0\n"
        );
        let new_src = format!(
            "{OPT_IN}\nSamplerState s0 : register(s0, space0); // 0x93, 0x00c00000, 0x14000000, 0\n"
        );

        // Seed previous published set.
        std::fs::write(&part_std, b"old-std").unwrap();
        std::fs::write(&part_wide, b"old-wide").unwrap();
        let initial = stage(&source, &old_src, &out_iface).unwrap();
        finalize_replacement(
            &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
            initial,
            true,
        )
        .unwrap();
        let old_iface = std::fs::read_to_string(&out_iface).unwrap();
        assert!(old_iface.contains("sampler 0 00000092 "));

        let assert_old_intact = || {
            assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std");
            assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide");
            assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), old_iface);
            for stray in [
                part_std.clone(),
                part_wide.clone(),
                part_iface.clone(),
                backup_path(&out_std),
                backup_path(&out_wide),
                backup_path(&out_iface),
                created_marker(&out_std),
                created_marker(&out_wide),
                created_marker(&out_iface),
                commit_marker(&out_iface),
            ] {
                assert!(!stray.exists(), "stray staging/backup file left behind: {}", stray.display());
            }
        };

        // 1. Second DXIL variant rename fails after first variant has already been replaced.
        std::fs::write(&part_std, b"new-std").unwrap();
        std::fs::write(&part_wide, b"new-wide").unwrap();
        let staged = stage(&source, &new_src, &out_iface).unwrap();
        let err = finalize_replacement_with(
            &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
            staged,
            true,
            |from, to| {
                if from == part_wide {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected wide rename failure"));
                }
                std::fs::rename(from, to)
            },
        )
        .unwrap_err();
        assert!(err.contains("injected wide rename failure"), "{err}");
        assert_old_intact();

        // 2. Both DXIL renames succeed, then interface write publish fails.
        std::fs::write(&part_std, b"new-std-2").unwrap();
        std::fs::write(&part_wide, b"new-wide-2").unwrap();
        let staged = stage(&source, &new_src, &out_iface).unwrap();
        let err = finalize_replacement_with(
            &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
            staged,
            true,
            |from, to| {
                if from == part_iface {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected interface publish failure"));
                }
                std::fs::rename(from, to)
            },
        )
        .unwrap_err();
        assert!(err.contains("injected interface publish failure"), "{err}");
        assert_old_intact();

        // 3. Both DXIL renames succeed, then interface removal fails.
        std::fs::write(&part_std, b"new-std-3").unwrap();
        std::fs::write(&part_wide, b"new-wide-3").unwrap();
        let staged = stage(&source, "", &out_iface).unwrap();
        let err = finalize_replacement_with(
            &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
            staged,
            true,
            |from, to| {
                if from == out_iface {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected interface remove failure"));
                }
                std::fs::rename(from, to)
            },
        )
        .unwrap_err();
        assert!(err.contains("injected interface remove failure"), "{err}");
        assert_old_intact();

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stale_prev_recovery_never_overwrites_existing_rename_target() {
        let root = test_scratch("stale-prev");
        let src_dir = root.join("src");
        let out_dir = root.join("out");
        let wide_dir = out_dir.join("heap-2097152");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&wide_dir).unwrap();

        let source = src_dir.join("water.compute.hlsl");
        let out_iface = out_dir.join("water.compute.interface");
        let out_std = out_dir.join("water.compute.dxil");
        let out_wide = wide_dir.join("water.compute.dxil");
        let part_std = out_std.with_extension("dxil.part");
        let part_wide = out_wide.with_extension("dxil.part");

        let new_src = format!(
            "{OPT_IN}\nSamplerState s0 : register(s0, space0); // 0x93, 0x00c00000, 0x14000000, 0\n"
        );

        let strict_rename = |from: &Path, to: &Path| -> io::Result<()> {
            if to.exists() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("destination already exists: {}", to.display()),
                ));
            }
            std::fs::rename(from, to)
        };

        // Seed an interrupted uncommitted publish:
        // - out_std: uncommitted new binary + v1 .prev backup
        // - out_wide: destination missing + v1 .prev backup
        // - out_iface: neither destination nor .prev
        std::fs::write(&out_std, b"uncommitted-std").unwrap();
        std::fs::write(backup_path(&out_std), b"v1-std").unwrap();
        std::fs::write(backup_path(&out_wide), b"v1-wide").unwrap();

        std::fs::write(&part_std, b"fresh-std").unwrap();
        std::fs::write(&part_wide, b"fresh-wide").unwrap();
        let staged = stage(&source, &new_src, &out_iface).unwrap();

        finalize_replacement_with(
            &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
            staged,
            true,
            strict_rename,
        )
        .unwrap();

        assert_eq!(std::fs::read(&out_std).unwrap(), b"fresh-std");
        assert_eq!(std::fs::read(&out_wide).unwrap(), b"fresh-wide");
        assert!(std::fs::read_to_string(&out_iface).unwrap().contains("sampler 0 00000093 "));
        for stray in [
            backup_path(&out_std),
            backup_path(&out_wide),
            backup_path(&out_iface),
            created_marker(&out_std),
            created_marker(&out_wide),
            created_marker(&out_iface),
            commit_marker(&out_iface),
            part_std,
            part_wide,
            out_iface.with_extension("interface.part"),
        ] {
            assert!(!stray.exists(), "stray file left behind: {}", stray.display());
        }

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mixed_interrupted_recovery_failure_preserves_remaining_backups_until_retry() {
        let root = test_scratch("mixed-recovery-fail");
        let src_dir = root.join("src");
        let out_dir = root.join("out");
        let wide_dir = out_dir.join("heap-2097152");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&wide_dir).unwrap();

        let source = src_dir.join("water.compute.hlsl");
        let out_iface = out_dir.join("water.compute.interface");
        let out_std = out_dir.join("water.compute.dxil");
        let out_wide = wide_dir.join("water.compute.dxil");
        let part_std = out_std.with_extension("dxil.part");
        let part_wide = out_wide.with_extension("dxil.part");
        let outputs = [out_std.as_path(), out_wide.as_path(), out_iface.as_path()];

        let v1_iface = format!("{HEADER}sampler 0 00000092 00c00000 14000000 00000000\n");
        let v2_src = format!(
            "{OPT_IN}\nSamplerState s0 : register(s0, space0); // 0x93, 0x00c00000, 0x14000000, 0\n"
        );

        // Seed mixed uncommitted crash: std already replaced (v2) with v1 backup,
        // wide moved to v1 backup (missing live), interface still v1.
        std::fs::write(&out_std, b"v2-std").unwrap();
        std::fs::write(backup_path(&out_std), b"v1-std").unwrap();
        std::fs::write(backup_path(&out_wide), b"v1-wide").unwrap();
        std::fs::write(&out_iface, &v1_iface).unwrap();

        // Inject a failure restoring out_wide.prev -> out_wide.
        let wide_bak = backup_path(&out_wide);
        let err = recover_outputs_with(
            &outputs,
            &out_iface,
            |from, to| {
                if from == wide_bak {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected recovery failure"));
                }
                std::fs::rename(from, to)
            },
            |path| std::fs::remove_file(path),
        )
        .unwrap_err();
        assert!(err.contains("injected recovery failure"), "{err}");
        // std was rolled back to v1 (NOT left at v2) and wide's v1 backup is still preserved on disk.
        assert_eq!(std::fs::read(&out_std).unwrap(), b"v1-std");
        assert!(wide_bak.exists());
        assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), v1_iface);

        // Next build: recovery completes cleanly and restores coherent v1, even when compile fails.
        std::fs::write(&part_std, b"broken-v2-std").unwrap();
        let staged_fail = stage(&source, &v2_src, &out_iface).unwrap();
        finalize_replacement(
            &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
            staged_fail,
            false,
        )
        .unwrap();
        assert_eq!(std::fs::read(&out_std).unwrap(), b"v1-std");
        assert_eq!(std::fs::read(&out_wide).unwrap(), b"v1-wide");
        assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), v1_iface);
        assert!(!backup_path(&out_std).exists() && !backup_path(&out_wide).exists());

        // Subsequent successful build publishes coherent v2 set cleanly.
        std::fs::write(&part_std, b"v2-std-final").unwrap();
        std::fs::write(&part_wide, b"v2-wide-final").unwrap();
        let staged_ok = stage(&source, &v2_src, &out_iface).unwrap();
        finalize_replacement(
            &[(part_std, out_std.clone()), (part_wide, out_wide.clone())],
            staged_ok,
            true,
        )
        .unwrap();
        assert_eq!(std::fs::read(&out_std).unwrap(), b"v2-std-final");
        assert_eq!(std::fs::read(&out_wide).unwrap(), b"v2-wide-final");
        assert!(std::fs::read_to_string(&out_iface).unwrap().contains("sampler 0 00000093 "));
        assert!(!commit_marker(&out_iface).exists());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
