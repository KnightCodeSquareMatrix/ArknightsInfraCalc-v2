use std::path::{Path, PathBuf};

use infra_core::export::MaaSchedule;
use infra_core::schedule::TimedRotationProfile;
use infra_core::Error;

pub(super) struct MaaOutputPaths {
    standard: Option<PathBuf>,
    preset: Option<PathBuf>,
    other_outputs: Vec<PathBuf>,
}

impl MaaOutputPaths {
    pub(super) fn from_args(args: &[String], profile: TimedRotationProfile) -> Result<Self, Error> {
        if !args.iter().any(|a| a == "--maa-preset-out") {
            // Preserve the legacy first-value rule, including filenames starting with '-'.
            let standard = args
                .windows(2)
                .find(|pair| pair[0] == "--maa-out")
                .map(|pair| PathBuf::from(&pair[1]));
            if standard.is_none() && args.last().is_some_and(|a| a == "--maa-out") {
                return Err(Error::msg("missing --maa-out <file.json>"));
            }
            return Ok(Self {
                standard,
                preset: None,
                other_outputs: Vec::new(),
            });
        }

        let path_for = |flag: &str| -> Result<Option<PathBuf>, Error> {
            let Some(index) = args.iter().position(|a| a == flag) else {
                return Ok(None);
            };
            if args[index + 1..].iter().any(|a| a == flag) {
                return Err(Error::msg(format!("{flag} must be supplied only once")));
            }
            let path = args
                .get(index + 1)
                .filter(|s| {
                    !s.trim().is_empty() && !s.starts_with("--") && *s != "-o" && *s != "-h"
                })
                .ok_or_else(|| Error::msg(format!("missing {flag} <file.json>")))?;
            Ok(Some(PathBuf::from(path)))
        };
        let standard = path_for("--maa-out")?;
        let preset = path_for("--maa-preset-out")?;
        if let Some(path) = &preset {
            if !profile.is_ordinary_main_backup() && !profile.is_ordinary_abc() {
                return Err(Error::msg(
                    "--maa-preset-out 只支持普通定时主备两班或 ABC 三班",
                ));
            }
            if let Some(other) = &standard {
                if same_output(path, other)? {
                    return Err(Error::msg("--maa-preset-out 与 --maa-out 须指定不同文件"));
                }
            }
        }
        Ok(Self {
            standard,
            preset,
            other_outputs: Vec::new(),
        })
    }

    pub(super) fn requested(&self) -> bool {
        self.standard.is_some() || self.preset.is_some()
    }

    /// Reserve the command's file destinations before the solver can write candidate reports.
    pub(super) fn protect_outputs(
        &mut self,
        args: &[String],
        profile: TimedRotationProfile,
        output_dir: Option<&Path>,
        candidate_dir: Option<&Path>,
        extra: impl IntoIterator<Item = Option<PathBuf>>,
    ) -> Result<(), Error> {
        if self.preset.is_none() {
            return Ok(());
        }
        self.other_outputs.extend(extra.into_iter().flatten());
        self.other_outputs
            .extend(super::prefix_shadow::prefix_shadow_out_from_args(args)?);
        let abc = profile.is_ordinary_abc();
        if let Some(dir) = output_dir {
            let shifts = if abc { 3 } else { 2 };
            self.other_outputs
                .extend((1..=shifts).map(|i| dir.join(format!("team_shift_{i}.json"))));
        }
        let candidate_dir = candidate_dir.filter(|_| abc);
        if let Some(dir) = candidate_dir {
            // ABC writes these reports inside the solver, before the CLI receives the result.
            self.other_outputs
                .extend(["N.json", "A.json", "B.json"].map(|file| dir.join(file)));
        }
        for dir in [output_dir, candidate_dir].into_iter().flatten() {
            let location = output_location(dir)?;
            for path in self
                .preset
                .iter()
                .chain(&self.standard)
                .chain(&self.other_outputs)
            {
                if output_location(path)? == location {
                    return Err(Error::msg(format!(
                        "输出文件与输出目录冲突: {}",
                        path.display()
                    )));
                }
            }
        }
        self.check_outputs()
    }

    // A file created since the preflight may now have a short name or case-insensitive alias.
    pub(super) fn check_outputs(&self) -> Result<(), Error> {
        for (index, path) in self.other_outputs.iter().enumerate() {
            for other in self
                .preset
                .iter()
                .chain(&self.standard)
                .chain(&self.other_outputs[..index])
            {
                if same_output(path, other)? {
                    return Err(Error::msg(format!(
                        "--maa-preset-out 模式下各输出须指定不同文件: {} 与 {}",
                        path.display(),
                        other.display()
                    )));
                }
            }
        }
        Ok(())
    }

    pub(super) fn write(
        &self,
        schedule: &MaaSchedule,
        profile: TimedRotationProfile,
        mut hint: impl FnMut(&Path),
    ) -> Result<(), Error> {
        let with_presets = self
            .preset
            .as_ref()
            .map(|_| schedule.with_preset_queues(profile))
            .transpose()?;
        if let Some(path) = &self.standard {
            self.check_outputs()?;
            schedule.save(path)?;
            hint(path);
        }
        if let (Some(path), Some(document)) = (&self.preset, with_presets) {
            self.check_outputs()?;
            if let Some(standard) = &self.standard {
                if same_output(standard, path)? {
                    return Err(Error::msg(
                        "--maa-preset-out 与 --maa-out 指向同一文件，已保留标准版，未写入预设版",
                    ));
                }
            }
            document.save(path)?;
            hint(path);
        }
        Ok(())
    }
}

fn same_output(left: &Path, right: &Path) -> Result<bool, Error> {
    #[cfg(windows)]
    for path in [left, right] {
        // Device paths and alternate streams can alias even a not-yet-created file.
        let raw = path.as_os_str().to_string_lossy().replace('/', "\\");
        let tail = match raw.as_bytes() {
            [drive, b':', rest @ ..] if drive.is_ascii_alphabetic() => rest,
            bytes => bytes,
        };
        if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") || tail.contains(&b':') {
            return Err(Error::msg(
                "--maa-preset-out 与其他文件同时输出时不支持 Windows 设备路径、扩展路径或数据流",
            ));
        }
    }
    if left.try_exists()? && right.try_exists()? {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let a = left.metadata()?;
            let b = right.metadata()?;
            return Ok((a.dev(), a.ino()) == (b.dev(), b.ino()));
        }
        #[cfg(windows)]
        return Ok(file_id(left)? == file_id(right)?);
    }
    Ok(output_location(left)? == output_location(right)?)
}

fn output_location(path: &Path) -> Result<PathBuf, Error> {
    use std::path::Component;
    let mut location = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        match part {
            Component::ParentDir => {
                location.pop();
            }
            Component::Normal(name) => {
                location.push(name);
                // Resolve symlinked ancestors even when the output directory is still missing.
                if location.try_exists()? || location.is_symlink() {
                    location = location.canonicalize()?;
                }
            }
            _ => location.push(part),
        }
    }
    #[cfg(windows)]
    {
        let key = location
            .to_string_lossy()
            .split(['\\', '/'])
            .map(|part| part.trim_end_matches([' ', '.']).to_uppercase())
            .collect::<Vec<_>>()
            .join("\\");
        location = key.into();
    }
    Ok(location)
}

#[cfg(windows)]
fn file_id(path: &Path) -> std::io::Result<(u32, u32, u32)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    // Query metadata without opening the output for reading or truncating existing contents.
    let file = std::fs::OpenOptions::new().access_mode(0).open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the handle for this call and info is valid writable storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}
