// SPDX-License-Identifier: MPL-2.0
//! Scoped persistence for this adapter. The explicit CrySirror envelope is
//! distinct from full Windows N2 slots. Native common/val.npf variables are
//! decoded separately; script/frame/backlog restoration is not inferred.
//! Slot zero retains global (#) values and read marks, not local ($) values.
use super::*;
use crysirror_core::image_processing::ImageProcessState;

pub(super) const COMMON: &str = "n2system-v1/common.json";
const NATIVE_COMMON: &str = "common/val.npf";
const FILE_LIMIT: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Common {
    pub schema: u32,
    pub flags: BTreeMap<String, Value>,
    pub arrays: crate::array::Arrays,
    pub read: BTreeMap<String, BTreeMap<String, bool>>,
    #[serde(default)]
    pub native_variables: Option<crate::native_save::Variables>,
}
impl Common {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == 1 && self.flags.len() <= 32766 && self.read.len() <= 4096,
            "N2System common-data schema/count"
        );
        self.arrays.validate()?;
        if let Some(native) = &self.native_variables {
            ensure!(native.global, "N2System common variable scope");
            native.encode()?;
        }
        for (name, value) in &self.flags {
            ensure!(name.len() <= 4096, "N2System common flag name");
            if let Value::Array(id, _) = value {
                ensure!(
                    self.arrays.nodes.contains_key(id),
                    "N2System common indexed root"
                );
            }
        }
        for (module, marks) in &self.read {
            vm::module_name(module)?;
            ensure!(
                marks.len() <= 32766 && marks.keys().all(|s| s.len() <= 4096),
                "N2System common read marks"
            );
        }
        Ok(())
    }
    pub fn load(
        storage: &dyn ClientStorage,
        material: Option<&crate::archive::ArchiveMaterial>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Self>> {
        let mut common = if storage.metadata(Mount::Save, COMMON)?.is_some() {
            let value: Self =
                serde_json::from_slice(&read(storage, &VfsPath::new(Mount::Save, COMMON)?)?)
                    .context("N2System CrySirror common data")?;
            value.validate()?;
            Some(value)
        } else {
            None
        };
        if storage.metadata(Mount::Save, NATIVE_COMMON)?.is_some() {
            let bytes = native_file::decode(
                storage,
                material,
                NATIVE_COMMON,
                read(storage, &VfsPath::new(Mount::Save, NATIVE_COMMON)?)?,
                FILE_LIMIT as usize,
                check,
            )?;
            let native = crate::native_save::Variables::decode(&bytes)?;
            ensure!(native.global, "N2System common NPF scope");
            let (flags, arrays) = native.values()?;
            // Original variables remain authoritative, including edits made
            // by the original runtime after a CrySirror session. The JSON
            // sidecar supplies portable read-history data independently.
            let mut value = common.take().unwrap_or_else(|| Self {
                schema: 1,
                ..Default::default()
            });
            value.flags = flags;
            value.arrays = arrays;
            value.native_variables = Some(native);
            value.validate()?;
            return Ok(Some(value));
        }
        Ok(common)
    }
}
pub(super) fn read(storage: &dyn ClientStorage, path: &VfsPath) -> Result<Vec<u8>> {
    let reader = storage.open_read(path)?;
    ensure!(
        reader.len()? <= FILE_LIMIT,
        "N2System scoped file byte budget"
    );
    crysirror_resource::read_all(reader.as_ref(), FILE_LIMIT)
}
pub(super) enum FileResult {
    Slot(Box<restore::Restore>),
    Value(Value),
    Common(Common),
}
fn native_path(path: &str) -> Result<VfsPath> {
    let normalized = path.replace('\\', "/");
    let normalized = normalized.trim_start_matches("./");
    VfsPath::new(Mount::Save, normalized).map_err(Into::into)
}

fn downscale_rgba_area(rgba: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return rgba.to_vec();
    }
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    for dy in 0..dst_h {
        let sy0 = ((dy as u64 * src_h as u64) / dst_h as u64) as u32;
        let sy1 = ((((dy + 1) as u64 * src_h as u64) + dst_h as u64 - 1) / dst_h as u64)
            .max(sy0 as u64 + 1)
            .min(src_h as u64) as u32;
        for dx in 0..dst_w {
            let sx0 = ((dx as u64 * src_w as u64) / dst_w as u64) as u32;
            let sx1 = ((((dx + 1) as u64 * src_w as u64) + dst_w as u64 - 1) / dst_w as u64)
                .max(sx0 as u64 + 1)
                .min(src_w as u64) as u32;
            let mut sum = [0u64; 4];
            let mut count = 0u64;
            for sy in sy0..sy1 {
                let row = (sy as usize) * (src_w as usize);
                for sx in sx0..sx1 {
                    let off = (row + sx as usize) * 4;
                    sum[0] += u64::from(rgba[off]);
                    sum[1] += u64::from(rgba[off + 1]);
                    sum[2] += u64::from(rgba[off + 2]);
                    sum[3] += u64::from(rgba[off + 3]);
                    count += 1;
                }
            }
            let out_off = ((dy as usize) * (dst_w as usize) + dx as usize) * 4;
            let denom = count.max(1);
            out[out_off] = ((sum[0] + denom / 2) / denom).min(255) as u8;
            out[out_off + 1] = ((sum[1] + denom / 2) / denom).min(255) as u8;
            out[out_off + 2] = ((sum[2] + denom / 2) / denom).min(255) as u8;
            out[out_off + 3] = ((sum[3] + denom / 2) / denom).min(255) as u8;
        }
    }
    out
}

impl N2SystemVm {
    fn save_thumbnail_dimensions(&self) -> [u32; 2] {
        let lookup = |name: &str| -> Option<u32> {
            self.machine
                .flags
                .get(name)
                .or_else(|| self.machine.variables.get(name))
                .and_then(|v| v.number().ok())
                .filter(|n| n.is_finite() && *n >= 1. && *n <= 4096.)
                .map(|n| n.round() as u32)
        };
        let default_w = (self.config.canvas[0] / 8).clamp(64, 320);
        let default_h = (self.config.canvas[1] / 8).clamp(48, 240);
        [
            lookup("SYSTEM_save_thumbnail_width").unwrap_or(default_w),
            lookup("SYSTEM_save_thumbnail_height").unwrap_or(default_h),
        ]
    }

    pub(super) fn native_storage(
        &mut self,
        host: &mut dyn HostServices,
        current: u32,
        state: &mut Execution,
        args: &Arguments<'_>,
        call: &Call,
    ) -> Result<bool> {
        if let Some(task) = &mut state.file {
            let Some(result) = task.try_take()? else {
                return Ok(false);
            };
            state.file = None;
            let value = match result {
                FileResult::Slot(restore) => {
                    // Applied at the owner boundary; this thread is replaced by
                    // the checkpoint's threads, so the call never completes.
                    self.pending_restore = Some(restore);
                    state.wait = Wait::Frame(self.frame);
                    return Ok(false);
                }
                FileResult::Value(value) => value,
                FileResult::Common(common) => {
                    // Original469890 replaces persistent flags; legacy JSON
                    // retains its prior merge policy. Neither mode invalidates
                    // arena IDs retained by the live local threads.
                    let mut remapped = common;
                    self.machine.merge_common(
                        &mut remapped.flags,
                        &remapped.arrays,
                        remapped.native_variables.is_some(),
                    )?;
                    self.read_marks = remapped.read;
                    Value::Null
                }
            };
            self.machine.complete(&mut state.thread, value)?;
            return Ok(true);
        }

        // Fast-path synchronous metadata existence checks: save-menu loops
        // (`SaveSet` / `SaveNew`) call `ExistSave(1..20)` 40–80 times in a row,
        // and `ClientStorage::metadata` is a fast non-blocking index lookup.
        if matches!(
            call.function,
            Builtin::ExistSave | Builtin::MountSavedata | Builtin::XBOX360_ExistContent
        ) {
            let slot = if call.function == Builtin::XBOX360_ExistContent {
                0
            } else {
                args.integer(0)?
            };
            ensure!((0..=9999).contains(&slot), "N2System save slot range");
            let path = if slot == 0 {
                COMMON.to_owned()
            } else {
                format!("n2system-v1/slots/{slot:04}.json")
            };
            let storage = self.storage.as_ref().unwrap();
            let exists = storage.metadata(Mount::Save, &path)?.is_some()
                || (slot == 0 && storage.metadata(Mount::Save, NATIVE_COMMON)?.is_some());
            self.machine
                .complete(&mut state.thread, Value::Boolean(exists))?;
            return Ok(true);
        }

        // For Save(slot > 0), grab a clean pre-interrupt gameplay thumbnail
        // (strictly below `INTERRUPT_ORDER_BASE`, so Save grids & QuickSave
        // toasts never contaminate `thum.npf`) and scale it to
        // `#SYSTEM_save_thumbnail_width × #SYSTEM_save_thumbnail_height`.
        let mut thumbnail: Option<Arc<dyn crysirror_core::image_processing::ImageResource>> = None;
        let thumb_target_size = self.save_thumbnail_dimensions();
        if call.function == Builtin::Save && args.integer(0)? != 0 {
            if state.capture.is_none() {
                if let Ok(job) =
                    self.begin_prefix_capture(host, [INTERRUPT_ORDER_BASE, i32::MIN], [0, 0, 0, 255])
                {
                    state.capture = Some(job);
                }
            }
            if let Some(job) = state.capture.as_mut() {
                match job.poll() {
                    Ok(ImageProcessState::Pending) => return Ok(false),
                    Ok(ImageProcessState::Ready(image)) => {
                        thumbnail = Some(image);
                        state.capture = None;
                    }
                    Ok(ImageProcessState::Failed(_)) | Err(_) => {
                        // Headless/presenter-less tests or unavailable capture
                        // must never block saving the slot checkpoint.
                        state.capture = None;
                    }
                }
            }
        }

        let storage = self.storage.as_ref().unwrap().clone();
        let material = self.config.archive_material.clone();
        let permit = match self.pool.as_ref().unwrap().reserve() {
            Ok(p) => p,
            Err(e) if e.is::<crysirror_tasks::CapacityExceeded>() => return Ok(false),
            Err(e) => return Err(e),
        };
        state.file = Some(match call.function {
            Builtin::Save if args.integer(0)? != 0 => {
                let slot = args.integer(0)?;
                ensure!((1..=9999).contains(&slot), "N2System save slot range");
                let pending = self.capture_checkpoint(host, current, state, slot as u32)?;
                permit.spawn(move |cancel| {
                    cancel.check()?;
                    let mut checkpoint = pending.checkpoint;
                    for (key, resource) in pending.images {
                        cancel.check()?;
                        let size = resource.size();
                        let surface = crysirror_image::ImageSurface {
                            width: size[0],
                            height: size[1],
                            rgba: resource.rgba().to_vec(),
                        };
                        let png = crysirror_image::encode_png_quick(&surface)?;
                        let png_base64 = checkpoint::encode_base64(&png);
                        checkpoint.embedded_images.insert(
                            key,
                            checkpoint::EmbeddedImageCp { size, png_base64 },
                        );
                    }
                    checkpoint.validate()?;
                    let bytes = serde_json::to_vec(&checkpoint)?;
                    ensure!(
                        bytes.len() as u64 <= FILE_LIMIT,
                        "N2System slot checkpoint byte budget"
                    );
                    cancel.check()?;
                    storage.write_atomic(
                        &VfsPath::new(Mount::Save, &format!("n2system-v1/slots/{slot:04}.json"))?,
                        &bytes,
                    )?;
                    // Best-effort save thumbnail at `#SYSTEM_save_path/%04d/thum.npf`,
                    // downscaled to `#SYSTEM_save_thumbnail_{width,height}`.
                    if let Some(thumb) = thumbnail {
                        cancel.check()?;
                        let src_size = thumb.size();
                        let [dst_w, dst_h] = thumb_target_size;
                        let rgba = downscale_rgba_area(
                            &thumb.rgba(),
                            src_size[0],
                            src_size[1],
                            dst_w,
                            dst_h,
                        );
                        let surface = crysirror_image::ImageSurface {
                            width: dst_w,
                            height: dst_h,
                            rgba,
                        };
                        if let Ok(png) = crysirror_image::encode_png_quick(&surface)
                            && (png.len() as u64) <= FILE_LIMIT
                        {
                            let _ = storage.write_atomic(
                                &VfsPath::new(
                                    Mount::Save,
                                    &format!("n2system-v1/{slot:04}/thum.npf"),
                                )?,
                                &png,
                            );
                        }
                    }
                    Ok(FileResult::Value(Value::Null))
                })?
            }
            Builtin::Save => {
                let common = Common {
                    schema: 1,
                    flags: self.machine.flags.clone(),
                    arrays: self.machine.arrays.reachable(self.machine.flags.values())?,
                    read: self.read_marks.clone(),
                    native_variables: None,
                };
                permit.spawn(move |cancel| {
                    cancel.check()?;
                    common.validate()?;
                    let bytes = serde_json::to_vec(&common)?;
                    ensure!(
                        bytes.len() as u64 <= FILE_LIMIT,
                        "N2System common-data byte budget"
                    );
                    // Always write canonical UTF-8 CrySirror common.json first so
                    // non-CP932 global `#` flags (e.g. Chinese save labels) never
                    // fail Save(0).
                    cancel.check()?;
                    storage.write_atomic(&VfsPath::new(Mount::Save, COMMON)?, &bytes)?;

                    // Best-effort native `common/val.npf` mirror when all flags fit CP932.
                    // If encoding fails, remove any stale `common/val.npf` so the next boot
                    // loads the fresh `n2system-v1/common.json` instead of stale native data.
                    let native_result = (|| -> Result<Vec<u8>> {
                        let previous = if storage.metadata(Mount::Save, NATIVE_COMMON)?.is_some() {
                            let raw = native_file::decode(
                                storage.as_ref(),
                                material.as_ref(),
                                NATIVE_COMMON,
                                read(storage.as_ref(), &VfsPath::new(Mount::Save, NATIVE_COMMON)?)?,
                                FILE_LIMIT as usize,
                                &|| cancel.check(),
                            )?;
                            Some(crate::native_save::Variables::decode(&raw)?)
                        } else {
                            None
                        };
                        ensure!(
                            previous.as_ref().is_none_or(|table| table.global),
                            "N2System common NPF scope"
                        );
                        let native = crate::native_save::Variables::from_values(
                            true,
                            &common.flags,
                            &common.arrays,
                            previous.as_ref(),
                        )?;
                        native_file::encode(
                            storage.as_ref(),
                            material.as_ref(),
                            NATIVE_COMMON,
                            &native.encode()?,
                            FILE_LIMIT as usize - 16,
                            &|| cancel.check(),
                        )
                    })();
                    match native_result {
                        Ok(native_bytes) => {
                            cancel.check()?;
                            storage.write_atomic(
                                &VfsPath::new(Mount::Save, NATIVE_COMMON)?,
                                &native_bytes,
                            )?;
                        }
                        Err(err) => {
                            log::warn!(
                                "N2System Save(0): skipping non-CP932 common/val.npf mirror (canonical common.json written): {err:#}"
                            );
                            let _ = storage.remove(&VfsPath::new(Mount::Save, NATIVE_COMMON)?);
                        }
                    }
                    Ok(FileResult::Value(Value::Null))
                })?
            }
            Builtin::Load if args.integer(0)? != 0 => {
                let slot = args.integer(0)?;
                ensure!((1..=9999).contains(&slot), "N2System load slot range");
                host.append_log(self.client, &format!("N2System: Load({slot}) requested"))?;
                let client = self.client;
                let catalog = self.catalog.as_ref().unwrap().clone();
                let config = self.config.clone();
                let existing: BTreeSet<String> = self.machine.modules.keys().cloned().collect();
                permit.spawn(move |cancel| {
                    restore::load_slot(
                        client,
                        storage,
                        catalog,
                        config,
                        existing,
                        slot as u32,
                        &cancel,
                    )
                    .map(|r| FileResult::Slot(Box::new(r)))
                })?
            }
            Builtin::Load => {
                permit.spawn(move |cancel| {
                    cancel.check()?;
                    Ok(FileResult::Common(
                        Common::load(storage.as_ref(), material.as_ref(), &|| cancel.check())?
                            .unwrap_or_else(|| Common {
                                schema: 1,
                                ..Default::default()
                            }),
                    ))
                })?
            }
            Builtin::ExistSave | Builtin::MountSavedata | Builtin::XBOX360_ExistContent => {
                let slot = if call.function == Builtin::XBOX360_ExistContent {
                    0
                } else {
                    args.integer(0)?
                };
                ensure!((0..=9999).contains(&slot), "N2System save slot range");
                let path = if slot == 0 {
                    COMMON.into()
                } else {
                    format!("n2system-v1/slots/{slot:04}.json")
                };
                permit.spawn(move |cancel| {
                    cancel.check()?;
                    let exists = storage.metadata(Mount::Save, &path)?.is_some()
                        || (slot == 0 && storage.metadata(Mount::Save, NATIVE_COMMON)?.is_some());
                    Ok(FileResult::Value(Value::Boolean(exists)))
                })?
            }
            Builtin::DeleteSaveFile => {
                let slot = args.integer(0)?;
                ensure!((0..=9999).contains(&slot), "N2System delete slot range");
                let path = if slot == 0 {
                    COMMON.into()
                } else {
                    format!("n2system-v1/slots/{slot:04}.json")
                };
                permit.spawn(move |cancel| {
                    cancel.check()?;
                    match storage.remove(&VfsPath::new(Mount::Save, &path)?) {
                        Ok(()) | Err(crysirror_core::Error::NotFound) => {}
                        Err(error) => return Err(error.into()),
                    }
                    if slot == 0 {
                        cancel.check()?;
                        match storage.remove(&VfsPath::new(Mount::Save, NATIVE_COMMON)?) {
                            Ok(()) | Err(Error::NotFound) => {}
                            Err(error) => return Err(error.into()),
                        }
                    } else {
                        let _ = storage.remove(&VfsPath::new(
                            Mount::Save,
                            &format!("n2system-v1/{slot:04}/thum.npf"),
                        )?);
                    }
                    Ok(FileResult::Value(Value::Null))
                })?
            }
            Builtin::ReadFile => {
                let path = native_path(&args.string(0)?)?;
                let encoding = self.config.encoding.clone();
                permit.spawn(move |cancel| {
                    cancel.check()?;
                    let value = if storage.metadata(Mount::Save, path.relative())?.is_some() {
                        crate::resource::decode(&read(storage.as_ref(), &path)?, &encoding)?
                    } else {
                        String::new()
                    };
                    Ok(FileResult::Value(Value::String(value)))
                })?
            }
            Builtin::WriteFile => {
                let path = native_path(&args.string(0)?)?;
                let text = args.string(1)?;
                // Accept both 2-argument WriteFile(path, text) and 3-argument WriteFile(path, text, append).
                let append = if args.len() > 2 { args.truth(2)? } else { false };
                let encoding = self.config.encoding.clone();
                permit.spawn(move |cancel| {
                    cancel.check()?;
                    let encoded = crate::resource::encode(&text, &encoding)?;
                    let mut bytes =
                        if append && storage.metadata(Mount::Save, path.relative())?.is_some() {
                            read(storage.as_ref(), &path)?
                        } else {
                            Vec::new()
                        };
                    ensure!(
                        bytes.len().saturating_add(encoded.len()) as u64 <= FILE_LIMIT,
                        "N2System file write byte budget"
                    );
                    bytes.extend_from_slice(&encoded);
                    cancel.check()?;
                    storage.write_atomic(&path, &bytes)?;
                    Ok(FileResult::Value(Value::Null))
                })?
            }
            _ => bail!("N2System non-storage call"),
        });
        Ok(false)
    }
}
