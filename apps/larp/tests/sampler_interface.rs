#[path = "../build_support/sampler_interface.rs"]
mod sampler_interface;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn scratch_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "larp-sampler-interface-{label}-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn generates_and_removes_water_shader_interfaces() {
    let root = scratch_dir("water");
    let replacements = [
        (
            "6871d6e4b3ac9a10.compute",
            include_str!("../../../shaders/replace/6871d6e4b3ac9a10.compute.hlsl"),
        ),
        (
            "926c46bab3b86bd6.compute",
            include_str!("../../../shaders/replace/926c46bab3b86bd6.compute.hlsl"),
        ),
    ];
    for (name, hlsl) in replacements {
        let source = root.join(format!("{name}.hlsl"));
        let output = root.join("out.interface");
        let staged = sampler_interface::stage(&source, hlsl, &output).unwrap();
        sampler_interface::finalize_replacement(&[], staged, true).unwrap();
        let generated = std::fs::read_to_string(&output).unwrap();
        let expected = [
            "sampler 0 00000092 00c00000 14000000 00000000",
            "sampler 1 00000092 00c00000 14500000 00000000",
            "sampler 2 00000000 00c00000 18500000 00000000",
            "sampler 3 000001b6 00c00000 18500000 00000000",
            "sampler 4 00003092 00c00000 18500000 00000000 compare",
            "sampler 5 00000092 00c00000 18500000 00000000",
        ];
        assert!(generated.lines().filter(|line| !line.starts_with('#')).eq(expected));
        let remove = sampler_interface::stage(&source, "", &output).unwrap();
        sampler_interface::finalize_replacement(&[], remove, true).unwrap();
        assert!(!output.exists());
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn failed_rebuild_preserves_previous_dxil_and_interface() {
    let root = scratch_dir("failed-rebuild");
    let src_dir = root.join("src");
    let out_dir = root.join("out");
    let wide_dir = out_dir.join("heap-2097152");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&wide_dir).unwrap();

    let name = "926c46bab3b86bd6.compute";
    let hlsl = include_str!("../../../shaders/replace/926c46bab3b86bd6.compute.hlsl");
    let source = src_dir.join(format!("{name}.hlsl"));
    let out_iface = out_dir.join(format!("{name}.interface"));
    let out_std = out_dir.join(format!("{name}.dxil"));
    let out_wide = wide_dir.join(format!("{name}.dxil"));
    let part_std = out_std.with_extension("dxil.part");
    let part_wide = out_wide.with_extension("dxil.part");
    let part_iface = out_iface.with_extension("interface.part");

    // Initial successful build publishes both variants and the generated interface.
    std::fs::write(&part_std, b"old-std-dxil").unwrap();
    std::fs::write(&part_wide, b"old-wide-dxil").unwrap();
    let initial = sampler_interface::stage(&source, hlsl, &out_iface).unwrap();
    assert!(!out_iface.exists(), "staging must not publish the interface before compile finishes");
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        initial,
        true,
    )
    .unwrap();
    let original_iface = std::fs::read_to_string(&out_iface).unwrap();
    assert!(original_iface.contains("sampler 0 00000092 "));
    assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide-dxil");

    // Case 1: sampler s0 changes (0x92 -> 0x93), one variant compiles to `.part`, the other fails.
    let edited = hlsl.replacen("0x92, 0x00c00000, 0x14000000, 0", "0x93, 0x00c00000, 0x14000000, 0", 1);
    assert_ne!(edited, hlsl);
    let staged_edit = sampler_interface::stage(&source, &edited, &out_iface).unwrap();
    std::fs::write(&part_std, b"new-std-dxil").unwrap();
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), original_iface);
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_edit,
        false,
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), original_iface);
    assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide-dxil");
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());

    // Case 2: opt-in marker is removed and rebuild fails — previous interface and DXIL remain intact.
    let without_opt_in = hlsl.replace("// larp: generate sampler interface", "");
    assert_ne!(without_opt_in, hlsl);
    let staged_remove = sampler_interface::stage(&source, &without_opt_in, &out_iface).unwrap();
    std::fs::write(&part_std, b"new-std-dxil-2").unwrap();
    assert!(out_iface.exists(), "staging removal must not delete the interface before compile finishes");
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_remove,
        false,
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), original_iface);
    assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide-dxil");
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());

    // Case 3: subsequent successful rebuild publishes both new variants and the updated interface.
    let staged_ok = sampler_interface::stage(&source, &edited, &out_iface).unwrap();
    std::fs::write(&part_std, b"final-std-dxil").unwrap();
    std::fs::write(&part_wide, b"final-wide-dxil").unwrap();
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_ok,
        true,
    )
    .unwrap();
    let updated_iface = std::fs::read_to_string(&out_iface).unwrap();
    assert!(updated_iface.contains("sampler 0 00000093 "));
    assert_eq!(std::fs::read(&out_std).unwrap(), b"final-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"final-wide-dxil");
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn publish_failure_on_second_variant_or_interface_restores_previous_outputs() {
    let root = scratch_dir("publish-rollback");
    let src_dir = root.join("src");
    let out_dir = root.join("out");
    let wide_dir = out_dir.join("heap-2097152");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&wide_dir).unwrap();

    let name = "926c46bab3b86bd6.compute";
    let hlsl = include_str!("../../../shaders/replace/926c46bab3b86bd6.compute.hlsl");
    let edited = hlsl.replacen("0x92, 0x00c00000, 0x14000000, 0", "0x93, 0x00c00000, 0x14000000, 0", 1);
    assert_ne!(edited, hlsl);

    let source = src_dir.join(format!("{name}.hlsl"));
    let out_iface = out_dir.join(format!("{name}.interface"));
    let out_std = out_dir.join(format!("{name}.dxil"));
    let out_wide = wide_dir.join(format!("{name}.dxil"));
    let part_std = out_std.with_extension("dxil.part");
    let part_wide = out_wide.with_extension("dxil.part");
    let part_iface = out_iface.with_extension("interface.part");

    // Brand-new build (no prior files): interface publish fails -> newly published DXILs are removed.
    std::fs::write(&part_std, b"brand-new-std").unwrap();
    std::fs::write(&part_wide, b"brand-new-wide").unwrap();
    let staged_new = sampler_interface::stage(&source, hlsl, &out_iface).unwrap();
    std::fs::remove_file(&part_iface).unwrap();
    assert!(
        sampler_interface::finalize_replacement(
            &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
            staged_new,
            true,
        )
        .is_err()
    );
    assert!(!out_std.exists() && !out_wide.exists() && !out_iface.exists());
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());

    // Seed an initial valid published set.
    std::fs::write(&part_std, b"old-std-dxil").unwrap();
    std::fs::write(&part_wide, b"old-wide-dxil").unwrap();
    let initial = sampler_interface::stage(&source, hlsl, &out_iface).unwrap();
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        initial,
        true,
    )
    .unwrap();
    let original_iface = std::fs::read_to_string(&out_iface).unwrap();

    // Case 1: first variant rename succeeds, second variant rename fails (missing wide `.part`).
    std::fs::write(&part_std, b"new-std-dxil").unwrap();
    let staged_v2_fail = sampler_interface::stage(&source, &edited, &out_iface).unwrap();
    assert!(
        sampler_interface::finalize_replacement(
            &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
            staged_v2_fail,
            true,
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide-dxil");
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), original_iface);
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());
    assert!(!out_std.with_extension("dxil.prev").exists());
    assert!(!out_wide.with_extension("dxil.prev").exists());
    assert!(!out_iface.with_extension("interface.prev").exists());

    // Case 2: both DXIL renames succeed, interface publish fails (missing `.interface.part`).
    std::fs::write(&part_std, b"new-std-dxil-2").unwrap();
    std::fs::write(&part_wide, b"new-wide-dxil-2").unwrap();
    let staged_iface_fail = sampler_interface::stage(&source, &edited, &out_iface).unwrap();
    std::fs::remove_file(&part_iface).unwrap();
    assert!(
        sampler_interface::finalize_replacement(
            &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
            staged_iface_fail,
            true,
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide-dxil");
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), original_iface);
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());
    assert!(!out_std.with_extension("dxil.prev").exists());
    assert!(!out_wide.with_extension("dxil.prev").exists());
    assert!(!out_iface.with_extension("interface.prev").exists());

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn recovers_stale_prev_backups_from_interrupted_publish() {
    let root = scratch_dir("stale-prev-recovery");
    let src_dir = root.join("src");
    let out_dir = root.join("out");
    let wide_dir = out_dir.join("heap-2097152");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&wide_dir).unwrap();

    let name = "926c46bab3b86bd6.compute";
    let hlsl = include_str!("../../../shaders/replace/926c46bab3b86bd6.compute.hlsl");
    let edited = hlsl.replacen("0x92, 0x00c00000, 0x14000000, 0", "0x93, 0x00c00000, 0x14000000, 0", 1);
    assert_ne!(edited, hlsl);

    let source = src_dir.join(format!("{name}.hlsl"));
    let out_iface = out_dir.join(format!("{name}.interface"));
    let out_std = out_dir.join(format!("{name}.dxil"));
    let out_wide = wide_dir.join(format!("{name}.dxil"));
    let part_std = out_std.with_extension("dxil.part");
    let part_wide = out_wide.with_extension("dxil.part");
    let prev_std = out_std.with_extension("dxil.prev");
    let prev_wide = out_wide.with_extension("dxil.prev");
    let prev_iface = out_iface.with_extension("interface.prev");
    let commit = out_iface.with_extension("publish.commit");
    let outputs = [out_std.as_path(), out_wide.as_path(), out_iface.as_path()];

    // Case 1: Brand-new uncommitted publish crash (std written with `.new`, wide/interface missing).
    std::fs::write(&out_std, b"half-new-std").unwrap();
    std::fs::write(out_std.with_extension("dxil.new"), b"").unwrap();
    sampler_interface::recover_outputs(&outputs, &out_iface).unwrap();
    assert!(!out_std.exists() && !out_std.with_extension("dxil.new").exists());

    // Seed an initial valid v1 set.
    std::fs::write(&part_std, b"v1-std").unwrap();
    std::fs::write(&part_wide, b"v1-wide").unwrap();
    let initial = sampler_interface::stage(&source, hlsl, &out_iface).unwrap();
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        initial,
        true,
    )
    .unwrap();
    let v1_iface = std::fs::read_to_string(&out_iface).unwrap();

    // Case 2: Mixed uncommitted crash — std already replaced with v2 (keeping v1 in `.prev`),
    // wide moved to `.prev` (missing live), interface still v1, no commit marker.
    // Even if the next compile fails, recovery must roll the ENTIRE set back to coherent v1.
    std::fs::rename(&out_std, &prev_std).unwrap();
    std::fs::write(&out_std, b"v2-uncommitted-std").unwrap();
    std::fs::rename(&out_wide, &prev_wide).unwrap();

    std::fs::write(&part_std, b"broken-retry-std").unwrap();
    let staged_retry_fail = sampler_interface::stage(&source, &edited, &out_iface).unwrap();
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_retry_fail,
        false,
    )
    .unwrap();
    assert_eq!(std::fs::read(&out_std).unwrap(), b"v1-std");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"v1-wide");
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), v1_iface);
    assert!(!prev_std.exists() && !prev_wide.exists() && !prev_iface.exists() && !commit.exists());
    assert!(!part_std.exists() && !part_wide.exists() && !out_iface.with_extension("interface.part").exists());

    // Subsequent successful retry publishes coherent v2 cleanly.
    std::fs::write(&part_std, b"v2-std").unwrap();
    std::fs::write(&part_wide, b"v2-wide").unwrap();
    let staged_v2 = sampler_interface::stage(&source, &edited, &out_iface).unwrap();
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_v2,
        true,
    )
    .unwrap();
    let v2_iface = std::fs::read_to_string(&out_iface).unwrap();
    assert_eq!(std::fs::read(&out_std).unwrap(), b"v2-std");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"v2-wide");
    assert!(v2_iface.contains("sampler 0 00000093 "));
    assert!(!prev_std.exists() && !prev_wide.exists() && !prev_iface.exists() && !commit.exists());

    // Case 3: Committed crash during backup cleanup (commit marker + stale `.prev` present).
    // Recovery keeps the committed v2 set and cleans up all `.prev` files and the commit marker.
    std::fs::write(&prev_std, b"v1-std").unwrap();
    std::fs::write(&prev_wide, b"v1-wide").unwrap();
    std::fs::write(&prev_iface, &v1_iface).unwrap();
    std::fs::write(&commit, b"").unwrap();
    sampler_interface::recover_outputs(&outputs, &out_iface).unwrap();
    assert_eq!(std::fs::read(&out_std).unwrap(), b"v2-std");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"v2-wide");
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), v2_iface);
    assert!(!prev_std.exists() && !prev_wide.exists() && !prev_iface.exists() && !commit.exists());

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn generated_to_handwritten_interface_handoff_is_atomic() {
    let root = scratch_dir("handwritten-handoff");
    let src_dir = root.join("src");
    let out_dir = root.join("out");
    let wide_dir = out_dir.join("heap-2097152");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&wide_dir).unwrap();

    let name = "926c46bab3b86bd6.compute";
    let hlsl = include_str!("../../../shaders/replace/926c46bab3b86bd6.compute.hlsl");
    let without_opt_in = hlsl.replace("// larp: generate sampler interface", "");
    assert_ne!(without_opt_in, hlsl);

    let source = src_dir.join(format!("{name}.hlsl"));
    let src_handwritten = src_dir.join(format!("{name}.interface"));
    let out_iface = out_dir.join(format!("{name}.interface"));
    let out_std = out_dir.join(format!("{name}.dxil"));
    let out_wide = wide_dir.join(format!("{name}.dxil"));
    let part_std = out_std.with_extension("dxil.part");
    let part_wide = out_wide.with_extension("dxil.part");
    let part_iface = out_iface.with_extension("interface.part");

    // Seed initial generated build.
    std::fs::write(&part_std, b"old-std-dxil").unwrap();
    std::fs::write(&part_wide, b"old-wide-dxil").unwrap();
    let initial = sampler_interface::stage(&source, hlsl, &out_iface).unwrap();
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        initial,
        true,
    )
    .unwrap();
    let original_generated = std::fs::read_to_string(&out_iface).unwrap();

    // Switch from generated to handwritten `.interface`; wide variant compile fails.
    let handwritten_text = "# Handwritten fallback interface.\nsampler 0 00000093 00c00000 14000000 00000000\n";
    std::fs::write(&src_handwritten, handwritten_text).unwrap();
    let staged_fail = sampler_interface::stage(&source, &without_opt_in, &out_iface).unwrap();
    assert_eq!(
        std::fs::read_to_string(&out_iface).unwrap(),
        original_generated,
        "staging a handwritten handoff must not publish before DXC completes"
    );
    std::fs::write(&part_std, b"new-std-dxil").unwrap();
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_fail,
        false,
    )
    .unwrap();
    assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide-dxil");
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), original_generated);
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());

    // Subsequent successful retry publishes both new DXIL variants and the handwritten interface together.
    let staged_ok = sampler_interface::stage(&source, &without_opt_in, &out_iface).unwrap();
    std::fs::write(&part_std, b"final-std-dxil").unwrap();
    std::fs::write(&part_wide, b"final-wide-dxil").unwrap();
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_ok,
        true,
    )
    .unwrap();
    assert_eq!(std::fs::read(&out_std).unwrap(), b"final-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"final-wide-dxil");
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), handwritten_text);
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());

    std::fs::remove_dir_all(&root).unwrap();
}
