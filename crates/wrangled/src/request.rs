//! Turns an [`OffloadRequest`] into a job: preset, destinations (by path or
//! by drive), tokens and folder template, the CLI's options on top. The
//! daemon does this so every client resolves a request the same way.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use wrangle_api::{OffloadRequest, PresetRef};
use wrangle_core::naming::{self, Preset, PresetDest, ResolvedDest, Tokens};
use wrangle_core::{ExistingFolder, JobSpec, VerifyMode};
use wrangle_hash::HashAlgo;
use wrangle_report::Format;

#[derive(Debug)]
pub struct Resolved {
    pub spec: JobSpec,
    pub formats: Vec<Format>,
    /// Naming warnings (card label vs the preset's pattern).
    pub notes: Vec<String>,
}

/// A preset file name: letters, digits, `-`, `_`, spaces; no path.
pub fn valid_preset_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 100
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
}

pub fn preset_path(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if !valid_preset_name(name) {
        return Err(format!(
            "bad preset name {name:?}: use letters, digits, '-', '_' and spaces"
        ));
    }
    Ok(dir.join(format!("{name}.toml")))
}

fn parse_formats(list: &[String]) -> Result<Vec<Format>, String> {
    if list.iter().any(|f| f.eq_ignore_ascii_case("none")) {
        return Ok(Vec::new());
    }
    let mut v = Vec::new();
    for f in list {
        let f = Format::from_str(f.trim())?;
        if !v.contains(&f) {
            v.push(f);
        }
    }
    Ok(v)
}

/// Merges preset and request into a job. `volumes` is only called when a
/// destination names a drive or the template uses `{dest_name}`.
pub fn resolve(
    req: &OffloadRequest,
    presets_dir: &Path,
    volumes: &dyn Fn() -> Result<Vec<wrangle_io::Volume>, String>,
) -> Result<Resolved, String> {
    if !req.source.is_absolute() {
        return Err(format!(
            "source must be an absolute path: {}",
            req.source.display()
        ));
    }
    let preset = match &req.preset {
        Some(PresetRef::Name(n)) => Preset::load(&preset_path(presets_dir, n)?)?,
        Some(PresetRef::Inline(p)) => {
            p.validate().map_err(|e| format!("preset: {e}"))?;
            p.clone()
        }
        None => Preset::default(),
    };
    let mut notes = Vec::new();
    let template = req.path.clone().or(preset.path.clone());
    let per_dest = template.as_deref().is_some_and(naming::uses_dest_name);
    let by_volume = preset
        .destinations
        .iter()
        .chain(&req.destinations)
        .any(|d| matches!(d, PresetDest::Volume(_)));
    let vols = if by_volume || per_dest {
        volumes()?
    } else {
        Vec::new()
    };
    let mut resolved: Vec<ResolvedDest> =
        naming::resolve_destinations(&preset.destinations, &vols)?;
    for d in &req.destinations {
        if let PresetDest::Path(p) = d {
            if !p.is_absolute() {
                return Err(format!(
                    "destination must be an absolute path: {}",
                    p.display()
                ));
            }
        }
    }
    for d in naming::resolve_destinations(&req.destinations, &vols)? {
        if !resolved.iter().any(|r| r.path == d.path) {
            resolved.push(d);
        }
    }
    let dests: Vec<PathBuf> = resolved.iter().map(|r| r.path.clone()).collect();
    if dests.is_empty() {
        return Err(
            "no destination: give --dest (repeatable) or a preset with destinations".into(),
        );
    }

    let mut custom: BTreeMap<String, String> = preset.tokens.clone();
    for (k, v) in &req.tokens {
        custom.insert(k.trim().to_string(), v.clone());
    }
    let date = match &req.date {
        Some(d) => naming::parse_date(d)?,
        None => naming::today(),
    };
    if let Some(n) = &req.card_name {
        naming::check_card_name(n)?;
    }
    // A card that mounts as "Untitled" is the card the user says it is.
    let label = req.card_name.clone().unwrap_or_else(|| {
        req.source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let camera = preset.camera_for(&label);
    if let Some(w) = preset.check_card_label(&label) {
        notes.push(w);
    }
    let tokens = Tokens::for_card(&req.source, &label, date, camera, &custom);
    let subfolders: Vec<PathBuf> = match &template {
        Some(t) if per_dest => resolved
            .iter()
            .map(|r| tokens.for_dest(&r.name).expand(t))
            .collect::<Result<_, _>>()?,
        Some(t) => vec![tokens.expand(t)?],
        None => vec![PathBuf::new()],
    };

    let mut spec = JobSpec::new(&req.source, dests);
    spec.card_name = req.card_name.clone();
    spec.selection = req.selection.clone();
    spec.subfolder = subfolders[0].clone();
    if per_dest {
        spec.subfolders = subfolders;
    }
    spec.existing = match (&req.existing, &preset.existing) {
        (Some(e), _) => *e,
        (None, Some(e)) => {
            ExistingFolder::from_str(e).map_err(|e| format!("preset existing: {e}"))?
        }
        (None, None) => ExistingFolder::Merge,
    };
    spec.unknown_devices_sign_off = req
        .unknown_devices_sign_off
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if let Some(m) = req.mode {
        spec.mode = m;
    } else if let Some(m) = &preset.mode {
        spec.mode = VerifyMode::from_str(m).map_err(|e| format!("preset mode: {e}"))?;
    }
    if let Some(h) = &req.hash {
        spec.algos = h.clone();
    } else if let Some(h) = &preset.hash {
        spec.algos = h
            .iter()
            .map(|x| HashAlgo::from_str(x).map_err(|e| format!("preset hash: {e}")))
            .collect::<Result<_, _>>()?;
    }
    if spec.algos.is_empty() {
        return Err("no hash algorithm given".into());
    }
    let copies = req
        .copies
        .map(|c| c as usize)
        .or(preset.copies)
        .unwrap_or(2);
    if copies == 0 {
        return Err("copies must be at least 1".into());
    }
    spec.min_copies = copies;
    // A selection is never SAFE TO FORMAT; its verdict says so.
    let whole_card = spec.selection.is_empty();
    if whole_card && copies > spec.destinations.len() {
        notes.push(format!(
            "{copies} copies are needed but there are only {} destination(s): \
             the card will not be SAFE TO FORMAT",
            spec.destinations.len()
        ));
    }
    if whole_card && spec.mode == VerifyMode::Inline {
        notes.push(
            "inline mode does not read the copies back: the card will not be SAFE TO FORMAT".into(),
        );
    }
    spec.legacy_mhl = req.legacy_mhl || preset.legacy_mhl.unwrap_or(false);
    spec.chunk_size = (req.chunk_mib.unwrap_or(8) as usize).clamp(1, 256) << 20;
    // Only the tokens that name things go into reports.
    let mut shown = tokens.values.clone();
    shown.insert("date".into(), date.format("%Y-%m-%d").to_string());
    if let Some(n) = &preset.name {
        shown.insert("preset".into(), n.clone());
    }
    spec.tokens = shown;

    let formats = match (&req.reports, &preset.reports) {
        (Some(r), _) => {
            let mut v = Vec::new();
            for f in r {
                if !v.contains(f) {
                    v.push(*f);
                }
            }
            v
        }
        (None, Some(r)) => parse_formats(r)?,
        (None, None) => Format::ALL.to_vec(),
    };
    Ok(Resolved {
        spec,
        formats,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute path on this OS: `/Volumes/X`, or `C:/Volumes/X` on
    /// Windows (where a path without a drive is not absolute).
    fn abs(p: &str) -> String {
        if cfg!(windows) && p.starts_with('/') {
            format!("C:{p}")
        } else {
            p.to_string()
        }
    }

    fn vol(mount: &str, label: &str, uuid: &str) -> wrangle_io::Volume {
        wrangle_io::Volume {
            mount: abs(mount).into(),
            label: Some(label.into()),
            uuid: Some(uuid.into()),
            fs: wrangle_io::FsType::Exfat,
        }
    }

    fn fake_volumes() -> Result<Vec<wrangle_io::Volume>, String> {
        Ok(vec![
            vol("/Volumes/SHUTTLE_1", "SHUTTLE_1", "AAAA-1111"),
            vol("/Volumes/RAID_01", "RAID_01", "BBBB-2222"),
        ])
    }

    fn req(source: &str) -> OffloadRequest {
        OffloadRequest {
            source: abs(source).into(),
            ..Default::default()
        }
    }

    fn preset(dir: &Path, text: &str) -> PresetRef {
        let text = text.replace("@RAID@", &abs("/Volumes/RAID"));
        std::fs::write(dir.join("p.toml"), text).unwrap();
        PresetRef::Name("p".into())
    }

    #[test]
    fn preset_names_drives_by_label_and_uuid_with_dest_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = req("/Volumes/A001");
        r.preset = Some(preset(
            dir.path(),
            r#"
            path = "Day01/{dest_name}"
            existing = "suffix"
            destinations = [
              { volume = "SHUTTLE_1" },
              { uuid = "bbbb-2222", path = "Offloads" },
            ]
            "#,
        ));
        r.unknown_devices_sign_off = Some(" JS ".into());
        let b = resolve(&r, dir.path(), &fake_volumes).unwrap();
        assert_eq!(
            b.spec.destinations,
            vec![
                PathBuf::from(abs("/Volumes/SHUTTLE_1")),
                PathBuf::from(abs("/Volumes/RAID_01/Offloads"))
            ]
        );
        assert_eq!(
            b.spec.subfolders,
            vec![
                PathBuf::from("Day01/SHUTTLE_1"),
                PathBuf::from("Day01/RAID_01")
            ]
        );
        assert_eq!(b.spec.existing, ExistingFolder::Suffix);
        assert_eq!(b.spec.unknown_devices_sign_off.as_deref(), Some("JS"));
    }

    #[test]
    fn unmounted_preset_drive_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = req("/Volumes/A001");
        r.preset = Some(preset(
            dir.path(),
            r#"destinations = [{ volume = "SHUTTLE_9" }]"#,
        ));
        let e = resolve(&r, dir.path(), &fake_volumes).unwrap_err();
        assert!(e.contains("SHUTTLE_9") && e.contains("not mounted"), "{e}");
        r.preset = Some(preset(
            dir.path(),
            r#"destinations = [{ volume = "SHUTTLE_1", path = "../x" }]"#,
        ));
        assert!(resolve(&r, dir.path(), &fake_volumes)
            .unwrap_err()
            .contains("relative"));
    }

    #[test]
    fn plain_paths_need_no_volume_lookup() {
        let mut r = req("/Volumes/A001");
        r.destinations = vec![PresetDest::Path(abs("/tmp/a").into())];
        r.existing = Some(ExistingFolder::Fail);
        let b = resolve(&r, Path::new("/nonexistent"), &|| {
            panic!("volumes not needed")
        })
        .unwrap();
        assert!(b.spec.subfolders.is_empty());
        assert_eq!(b.spec.existing, ExistingFolder::Fail);
    }

    #[test]
    fn preset_and_request_merge() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = req("/Volumes/A003");
        r.preset = Some(preset(
            dir.path(),
            r#"
            name = "Feature"
            path = "{production}/{date:%Y%m%d}_Day{shootday:02}/{camera}"
            destinations = ["@RAID@"]
            hash = ["md5"]
            reports = ["csv"]
            [tokens]
            production = "Night"
            shootday = "2"
            [[camera_rules]]
            pattern = '^A\d{3}'
            camera = "A"
            "#,
        ));
        r.destinations = vec![PresetDest::Path(abs("/Volumes/SHUTTLE").into())];
        r.tokens.insert("shootday".into(), "3".into());
        r.date = Some("2026-12-03".into());
        let b = resolve(&r, dir.path(), &fake_volumes).unwrap();
        assert_eq!(
            b.spec.destinations,
            vec![
                PathBuf::from(abs("/Volumes/RAID")),
                PathBuf::from(abs("/Volumes/SHUTTLE"))
            ]
        );
        assert_eq!(b.spec.subfolder, PathBuf::from("Night/20261203_Day03/A"));
        assert_eq!(b.spec.algos, vec![HashAlgo::Md5]);
        assert_eq!(b.formats, vec![Format::Csv]);
        assert_eq!(b.spec.tokens["preset"], "Feature");
        assert_eq!(b.spec.tokens["camera"], "A");
    }

    #[test]
    fn copies_that_cannot_be_met_are_named_and_zero_is_refused() {
        let mut r = req("/Volumes/Untitled");
        r.destinations = vec![PresetDest::Path(abs("/tmp").into())];
        r.copies = Some(3);
        let b = resolve(&r, Path::new("/x"), &fake_volumes).unwrap();
        assert!(
            b.notes.iter().any(|n| n.contains("only 1 destination")),
            "{:?}",
            b.notes
        );
        r.copies = Some(1);
        r.mode = Some(VerifyMode::Inline);
        let b = resolve(&r, Path::new("/x"), &fake_volumes).unwrap();
        assert!(
            b.notes.iter().any(|n| n.contains("inline")),
            "{:?}",
            b.notes
        );
        r.copies = Some(0);
        assert!(resolve(&r, Path::new("/x"), &fake_volumes).is_err());
    }

    #[test]
    fn a_card_name_is_the_label_for_rules_and_tokens() {
        let mut r = req("/Volumes/Untitled");
        r.destinations = vec![PresetDest::Path(abs("/tmp").into())];
        r.path = Some("{camera}/{source_name}".into());
        r.preset = Some(PresetRef::Inline(Preset {
            card_pattern: Some(r"^A\d{3}$".into()),
            camera_rules: vec![wrangle_core::naming::CameraRule {
                pattern: "^A".into(),
                camera: "CamA".into(),
            }],
            ..Default::default()
        }));
        r.card_name = Some("A001".into());
        r.copies = Some(1);
        let b = resolve(&r, Path::new("/x"), &fake_volumes).unwrap();
        assert_eq!(b.spec.card_name.as_deref(), Some("A001"));
        assert_eq!(b.spec.subfolder, PathBuf::from("CamA/Untitled"));
        assert_eq!(b.spec.tokens["reel"], "A001");
        assert!(b.notes.is_empty(), "{:?}", b.notes);

        r.card_name = Some("a/b".into());
        let e = resolve(&r, Path::new("/x"), &fake_volumes).unwrap_err();
        assert!(e.contains("bad card name"), "{e}");
    }

    #[test]
    fn inline_preset_is_validated() {
        let mut r = req("/Volumes/A003");
        let p = Preset {
            card_pattern: Some("[".into()),
            ..Default::default()
        };
        r.preset = Some(PresetRef::Inline(p));
        r.destinations = vec![PresetDest::Path(abs("/tmp").into())];
        assert!(resolve(&r, Path::new("/x"), &fake_volumes)
            .unwrap_err()
            .contains("card_pattern"));
    }

    #[test]
    fn missing_token_and_relative_paths_are_errors() {
        let mut r = req("/Volumes/A003");
        r.destinations = vec![PresetDest::Path(abs("/tmp").into())];
        r.path = Some("{production}".into());
        assert!(resolve(&r, Path::new("/x"), &fake_volumes)
            .unwrap_err()
            .contains("--token production="));
        let r = req("A003");
        assert!(resolve(&r, Path::new("/x"), &fake_volumes)
            .unwrap_err()
            .contains("absolute"));
    }

    #[test]
    fn empty_report_list_disables_reports() {
        let mut r = req("/Volumes/A003");
        r.destinations = vec![PresetDest::Path(abs("/tmp").into())];
        r.reports = Some(Vec::new());
        assert!(resolve(&r, Path::new("/x"), &fake_volumes)
            .unwrap()
            .formats
            .is_empty());
        assert!(!valid_preset_name("../evil"));
        assert!(valid_preset_name("Feature Day 1"));
    }
}
