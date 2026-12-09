//! Partition images that come over sideload: what an image is from its
//! header and ramdisk, which partitions it can go to, and writing it to
//! them the way fastboot does.

use abootimg_oxide::binrw::io::Cursor;
use abootimg_oxide::binrw::BinRead;
use abootimg_oxide::{Header, VendorHeader};
use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use skyward_vab::Slot;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const BOOT_MAGIC: &[u8] = b"ANDROID!";
const VENDOR_BOOT_MAGIC: &[u8] = b"VNDRBOOT";
/// A dtbo image starts with this, big-endian.
const DTBO_MAGIC: &[u8] = &[0xd7, 0xb7, 0xab, 0x1e];
const VBMETA_MAGIC: &[u8] = b"AVB0";

/// How a ramdisk is packed, by its first bytes: LZ4 in the legacy framing
/// Android uses or the standard one, gzip, or a bare newc archive.
const LZ4_LEGACY: &[u8] = &[0x02, 0x21, 0x4c, 0x18];
const LZ4_FRAME: &[u8] = &[0x04, 0x22, 0x4d, 0x18];
const GZIP: &[u8] = &[0x1f, 0x8b];
const NEWC: &[u8] = b"070701";

/// Where a recovery's ramdisk keeps its program, now and in older layouts.
const RECOVERY_PROGRAMS: [&str; 2] = ["system/bin/recovery", "sbin/recovery"];

/// A signed image ends with a footer that locates its signature, and the
/// bootloader looks for it in the last bytes of the partition.
const FOOTER_MAGIC: &[u8] = b"AVBf";
const FOOTER_LEN: u64 = 64;

const CHUNK: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    /// A boot image; what it carries decides where it can go.
    Boot { kernel: bool, ramdisk: Ramdisk },
    VendorBoot,
    Dtbo,
    Vbmeta,
    /// A whole-super image; exposed to the picker but not written by this merge.
    Super,
    /// A raw or sparse filesystem image.
    Filesystem(Filesystem),
    /// An image whose destination is inferred from its file name.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filesystem { Erofs, Ext4, F2fs }

impl Filesystem {
    pub fn name(self) -> &'static str {
        match self { Self::Erofs => "erofs", Self::Ext4 => "ext4", Self::F2fs => "f2fs" }
    }
}

/// Encoded-image summary. The writer revalidates the sparse stream before use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout { pub size: u64, pub sparse: bool }

impl Layout {
    pub fn whole(size: u64) -> Self { Self { size, sparse: false } }

    pub fn read<R: Read + Seek>(file: &mut R, len: u64) -> Result<Self> {
        let mut magic = [0u8; 4];
        file.seek(SeekFrom::Start(0)).context("rewind the image")?;
        if len >= 4 {
            file.read_exact(&mut magic).context("read the image magic")?;
        }
        if magic == crate::sparse::MAGIC {
            let plan = crate::sparse::Plan::parse(file).context("validate the sparse image layout")?;
            Ok(Self { size: plan.size, sparse: true })
        } else {
            Ok(Self::whole(len))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image { pub kind: ImageKind, pub layout: Layout }

pub fn open<R: Read + Seek>(file: &mut R, len: u64) -> Result<Image> {
    let layout = Layout::read(file, len)?;
    file.seek(SeekFrom::Start(0)).context("rewind the image")?;
    let mut head = vec![0u8; 8192.min(len as usize)];
    file.read_exact(&mut head).context("read the image header")?;
    let kind = detect(file, &head)?.unwrap_or(ImageKind::Other);
    Ok(Image { kind, layout })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place { Slotted, Single, Logical }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target { pub name: String, pub place: Place }

/// The ramdisk a boot image carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ramdisk {
    None,
    /// The one that starts Android.
    Generic,
    /// A recovery's, which holds the recovery program.
    Recovery,
}

impl ImageKind {
    /// The partitions an image of this kind can go to, the likeliest first.
    /// A recovery that brings its own kernel can also be the boot image of
    /// a phone whose recovery lives in boot; without one it needs boot's.
    pub fn partitions(self) -> &'static [&'static str] {
        match self {
            ImageKind::Boot { kernel: true, ramdisk: Ramdisk::Recovery } => &["recovery", "boot"],
            ImageKind::Boot { kernel: false, ramdisk: Ramdisk::Recovery } => &["recovery"],
            ImageKind::Boot { kernel: true, .. } => &["boot"],
            ImageKind::Boot { kernel: false, .. } => &["init_boot"],
            ImageKind::VendorBoot => &["vendor_boot"],
            ImageKind::Dtbo => &["dtbo"],
            ImageKind::Vbmeta => &["vbmeta", "vbmeta_system", "vbmeta_vendor"],
            ImageKind::Filesystem(_) => &["system", "system_ext", "product", "vendor", "odm", "vendor_dlkm", "odm_dlkm", "system_dlkm"],
            ImageKind::Super | ImageKind::Other => &[],
        }
    }
}

/// The image `file` holds, from `head`, its first bytes, and for a boot
/// image its ramdisk; `None` when it is no image this recovery writes.
pub fn detect<R: Read + Seek>(file: &mut R, head: &[u8]) -> Result<Option<ImageKind>> {
    if head.starts_with(crate::sparse::MAGIC) {
        let plan = crate::sparse::Plan::parse(file)?;
        let mut expanded = plan.reader(file);
        // LP geometry magic is at byte 4096, beyond a 4 KiB header.
        let mut head = Vec::with_capacity(8192);
        (&mut expanded).take(8192).read_to_end(&mut head).context("read the sparse image's expanded header")?;
        return detect_raw(&mut expanded, &head);
    }
    detect_raw(file, head)
}

fn detect_raw<R: Read + Seek>(file: &mut R, head: &[u8]) -> Result<Option<ImageKind>> {
    if head.starts_with(BOOT_MAGIC) {
        let header = Header::parse(&mut Cursor::new(head)).context("read the boot image header")?;
        let kernel = header.kernel_size() > 0;
        let ramdisk = match header.ramdisk_size() {
            0 => Ramdisk::None,
            size => {
                file.seek(SeekFrom::Start(header.ramdisk_position() as u64)).context("seek to the ramdisk")?;
                ramdisk(file.take(u64::from(size))).context("read the ramdisk")?
            }
        };
        ensure!(kernel || ramdisk != Ramdisk::None, "the boot image holds neither a kernel nor a ramdisk");
        return Ok(Some(ImageKind::Boot { kernel, ramdisk }));
    }
    if head.starts_with(VENDOR_BOOT_MAGIC) {
        VendorHeader::read(&mut Cursor::new(head)).context("read the vendor boot image header")?;
        return Ok(Some(ImageKind::VendorBoot));
    }
    if head.starts_with(DTBO_MAGIC) {
        return Ok(Some(ImageKind::Dtbo));
    }
    if head.starts_with(VBMETA_MAGIC) {
        return Ok(Some(ImageKind::Vbmeta));
    }
    if head.get(4096..4100) == Some(b"gDla") {
        return Ok(Some(ImageKind::Super));
    }
    if head.get(1080..1082) == Some(&[0x53, 0xef]) {
        return Ok(Some(ImageKind::Filesystem(Filesystem::Ext4)));
    }
    if head.get(1024..1028) == Some(&[0xe2, 0xe1, 0xf5, 0xe0]) {
        return Ok(Some(ImageKind::Filesystem(Filesystem::Erofs)));
    }
    if head.get(1024..1028) == Some(&[0x10, 0x20, 0xf5, 0xf2]) {
        return Ok(Some(ImageKind::Filesystem(Filesystem::F2fs)));
    }
    Ok(Some(ImageKind::Other))
}

/// Whether a packed ramdisk is a recovery's, by the names in its archive.
fn ramdisk(packed: impl Read) -> Result<Ramdisk> {
    Ok(match holds(packed, |name| RECOVERY_PROGRAMS.contains(&name))? {
        true => Ramdisk::Recovery,
        false => Ramdisk::Generic,
    })
}

/// Whether a packed ramdisk has an entry whose name `wanted` picks.
fn holds(packed: impl Read, wanted: impl Fn(&str) -> bool) -> Result<bool> {
    Ok(find(packed, wanted, |_| Ok(()))?.is_some())
}

/// What `take` makes of the first entry of a packed ramdisk whose name
/// `wanted` picks, read from its start; none when no entry's name is
/// picked.
fn find<T>(packed: impl Read, wanted: impl Fn(&str) -> bool, take: impl FnOnce(&mut dyn Read) -> Result<T>) -> Result<Option<T>> {
    let mut packed = BufReader::new(packed);
    let start = packed.fill_buf().context("read the ramdisk's first bytes")?;
    let mut rest: Box<dyn Read + '_> = if start.starts_with(LZ4_LEGACY) || start.starts_with(LZ4_FRAME) {
        Box::new(lz4_flex::frame::FrameDecoder::new(packed))
    } else if start.starts_with(GZIP) {
        Box::new(flate2::bufread::MultiGzDecoder::new(packed))
    } else if start.starts_with(NEWC) {
        Box::new(packed)
    } else {
        bail!("a ramdisk packed in an unknown way, starting {:02x?}", &start[..start.len().min(4)]);
    };
    loop {
        let mut entry = cpio::NewcReader::new(rest).context("read a ramdisk entry")?;
        if entry.entry().is_trailer() {
            return Ok(None);
        }
        if wanted(entry.entry().name().trim_start_matches("./")) {
            return take(&mut entry).map(Some);
        }
        rest = entry.finish().context("read past a ramdisk entry")?;
    }
}

/// Whether `file` is a Skyward recovery: a boot image whose ramdisk carries
/// the device configuration Skyward is packed with, packed in one of the
/// ways read here, as Skyward packs it.
pub fn is_skyward<R: Read + Seek>(file: &mut R) -> Result<bool> {
    Ok(device_config(file)?.is_some())
}

/// The device configuration a Skyward recovery carries in its ramdisk;
/// none when `file` is no Skyward recovery.
pub fn device_config<R: Read + Seek>(file: &mut R) -> Result<Option<Vec<u8>>> {
    let mut head = Vec::with_capacity(4096);
    file.take(4096).read_to_end(&mut head).context("read the image's first bytes")?;
    if !head.starts_with(BOOT_MAGIC) {
        return Ok(None);
    }
    let header = Header::parse(&mut Cursor::new(&head)).context("read the boot image header")?;
    if header.ramdisk_size() == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(header.ramdisk_position() as u64)).context("seek to the ramdisk")?;
    let mut ramdisk = BufReader::new(file.take(u64::from(header.ramdisk_size())));
    let start = ramdisk.fill_buf().context("read the ramdisk's first bytes")?;
    if ![LZ4_LEGACY, LZ4_FRAME, GZIP, NEWC].iter().any(|magic| start.starts_with(magic)) {
        return Ok(None);
    }
    let read = |entry: &mut dyn Read| {
        let mut config = Vec::new();
        entry.read_to_end(&mut config).context("read the device configuration")?;
        Ok(config)
    };
    find(ramdisk, |name| name == skyward_config::ramdisk::CONFIG, read).context("read the ramdisk")
}

/// The partition `name` of `slot` among the links in `dir`.
pub fn device(dir: &Path, name: &str, slot: Slot) -> PathBuf {
    dir.join(format!("{name}{}", slot.suffix()))
}

/// The partitions `kind` fits that this phone has in both slots, among the
/// links in `dir`, the likeliest first.
pub fn partitions(kind: ImageKind, dir: &Path) -> Result<Vec<&'static str>> {
    let mut found = Vec::new();
    for name in kind.partitions() {
        let mut has = true;
        for slot in [Slot::A, Slot::B] {
            let path = device(dir, name, slot);
            has &= path.try_exists().with_context(|| format!("look for {}", path.display()))?;
        }
        if has {
            found.push(*name);
        }
    }
    Ok(found)
}

/// Read-only filesystem choices from the existing A/B partition inventory.
/// Merely listing choices never creates a logical mapping.
pub fn filesystem_partitions(dir: &Path, logical_a: &[String], logical_b: &[String]) -> Result<Vec<&'static str>> {
    let mut found = Vec::new();
    for &name in ImageKind::Filesystem(Filesystem::Ext4).partitions() {
        let mut has = true;
        for (slot, logical) in [(Slot::A, logical_a), (Slot::B, logical_b)] {
            let path = device(dir, name, slot);
            has &= logical.iter().any(|base| base == name) || path.try_exists().with_context(|| format!("look for {}", path.display()))?;
        }
        if has {
            found.push(name);
        }
    }
    Ok(found)
}

/// A detected partition basename, including targets this image must not write.
/// Listing is read-only: no mapper, resize, target open, or image write occurs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageTarget {
    pub name: String,
    pub slots: Vec<Slot>,
    pub shared: bool,
    pub logical: bool,
    pub unavailable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetBlock {
    IncompatibleKind,
    MissingSlots,
    LogicalKind,
    Unavailable,
    UnsupportedKind,
}

impl ImageTarget {
    pub fn partition(&self, kind: ImageKind) -> Option<Target> {
        self.blocked(kind).is_none().then(|| Target {
            name: self.name.clone(),
            // A shared alias must not turn a complete A/B target into an
            // empty slot list. Single-only entries remain blocked above.
            place: if self.logical { Place::Logical } else { Place::Slotted },
        })
    }

    pub fn blocked(&self, kind: ImageKind) -> Option<TargetBlock> {
        if matches!(kind, ImageKind::Super | ImageKind::Other) {
            Some(TargetBlock::UnsupportedKind)
        } else if self.unavailable {
            Some(TargetBlock::Unavailable)
        } else if !kind.partitions().contains(&self.name.as_str()) {
            Some(TargetBlock::IncompatibleKind)
        } else if ![Slot::A, Slot::B].iter().all(|slot| self.slots.contains(slot)) {
            Some(TargetBlock::MissingSlots)
        } else if self.logical && !matches!(kind, ImageKind::Filesystem(_)) {
            Some(TargetBlock::LogicalKind)
        } else {
            None
        }
    }

    pub fn blocked_reason(&self, kind: ImageKind) -> Option<&'static str> {
        match self.blocked(kind)? {
            TargetBlock::IncompatibleKind => Some("image kind does not match this partition"),
            TargetBlock::MissingSlots => Some("partition is not present in both slots"),
            TargetBlock::LogicalKind => Some("logical targets only accept compatible filesystem images"),
            TargetBlock::Unavailable if self.logical && self.name.ends_with("-cow") => Some("LP metadata marks this copy-on-write entry as display-only"),
            TargetBlock::Unavailable => Some("partition link or logical metadata is unavailable"),
            TargetBlock::UnsupportedKind => Some("whole-super and filename-only images are not writable in this staged merge"),
        }
    }
}

/// Merge by-name entries and full LP metadata inventories. A false LP status
/// remains unavailable even when a by-name entry has the same basename.
pub fn target_inventory_with_status(
    dir: &Path,
    logical_a: &[(String, bool)],
    logical_b: &[(String, bool)],
) -> Result<Vec<ImageTarget>> {
    let mut found = std::collections::BTreeMap::<String, ImageTarget>::new();
    let mut add = |name: String, slot: Option<Slot>, logical: bool, unavailable: bool| {
        let target = found.entry(name.clone()).or_insert_with(|| ImageTarget {
            name, slots: Vec::new(), shared: false, logical: false, unavailable: false,
        });
        if let Some(slot) = slot {
            if !target.slots.contains(&slot) { target.slots.push(slot); }
        } else {
            target.shared = true;
        }
        target.logical |= logical;
        target.unavailable |= unavailable;
    };
    for entry in std::fs::read_dir(dir).with_context(|| format!("list partition links in {}", dir.display()))? {
        let entry = entry.context("read a partition link")?;
        if entry.file_type().context("read partition entry type")?.is_dir() { continue; }
        let full = entry.file_name().to_string_lossy().into_owned();
        let (base, slot) = if let Some(base) = full.strip_suffix("_a") {
            (base.to_string(), Some(Slot::A))
        } else if let Some(base) = full.strip_suffix("_b") {
            (base.to_string(), Some(Slot::B))
        } else {
            (full, None)
        };
        let unavailable = !entry.path().try_exists().with_context(|| format!("look for {}", entry.path().display()))?;
        add(base, slot, false, unavailable);
    }
    for (slot, logical) in [(Slot::A, logical_a), (Slot::B, logical_b)] {
        for (base, available) in logical {
            add(base.clone(), Some(slot), true, !available);
        }
    }
    Ok(found.into_values().map(|mut target| {
        target.slots.sort_by_key(|slot| if *slot == Slot::A { 0 } else { 1 });
        target
    }).collect())
}

/// Compatibility adapter for callers with usable LP basenames only.
pub fn target_inventory(dir: &Path, logical_a: &[String], logical_b: &[String]) -> Result<Vec<ImageTarget>> {
    let a: Vec<_> = logical_a.iter().cloned().map(|name| (name, true)).collect();
    let b: Vec<_> = logical_b.iter().cloned().map(|name| (name, true)).collect();
    target_inventory_with_status(dir, &a, &b)
}

/// Upstream 0.5.1 filename normalization, retained for callers that need it.
pub fn named(file_name: &str) -> &str {
    let stem = file_name.rsplit_once('.').map_or(file_name, |(stem, _)| stem);
    [Slot::A, Slot::B].iter().find_map(|slot| stem.strip_suffix(slot.suffix())).unwrap_or(stem)
}

/// Upstream target vocabulary. This inventory is descriptive only; R11's
/// picker must use `ImageTarget::partition` and the R10 complete-slot gate.
pub fn targets(kind: ImageKind, named: Option<&str>, dir: &Path, logical: &[String]) -> Result<Vec<Target>> {
    let mut found = Vec::new();
    for name in kind.partitions() {
        let mut has = true;
        for slot in [Slot::A, Slot::B] {
            has &= device(dir, name, slot).try_exists().with_context(|| format!("look for {}", device(dir, name, slot).display()))?;
        }
        if has {
            found.push(Target { name: (*name).to_string(), place: Place::Slotted });
        }
    }
    if matches!(kind, ImageKind::Filesystem(_)) {
        for name in logical {
            if !found.iter().any(|target: &Target| target.name == *name) {
                found.push(Target { name: name.clone(), place: Place::Logical });
            }
        }
    }
    if let Some(name) = named {
        if let Some(index) = found.iter().position(|target| target.name == name) {
            found[..=index].rotate_right(1);
        }
    }
    Ok(found)
}

/// The expanded capacity required by a completely validated image source.
/// This preflight opens no target and creates no logical mapping.
pub fn expanded_size<R: Read + Seek>(image: &mut R, len: u64) -> Result<u64> {
    expanded_size_controlled(image, len, &mut || false).map_err(Into::into)
}

/// Validate the complete source with cancellation, before any target is opened.
/// A cancelled preflight is always unwritten. The runtime also wraps initial
/// identification reads/seeks in cancellation checks before a choice is shown.
pub fn expanded_size_controlled<R: Read + Seek>(
    image: &mut R,
    len: u64,
    cancelled: &mut dyn FnMut() -> bool,
) -> std::result::Result<u64, FlashError> {
    let mut control = FlashControl { cancelled, stopped: false, may_have_changed: false };
    let checked = (|| {
        control.checkpoint()?;
        Ok(source_plan(image, len, &mut control)?.map_or(len, |plan| plan.size))
    })();
    checked.map_err(|error| FlashError { may_have_changed: false, cancelled: control.stopped, error })
}

/// Check all ordinary partition targets before a caller restores a boot set.
/// `expanded` comes from complete source validation. No target is written.
/// The writer repeats its gates, since restoration or another opener can race.
pub fn preflight_partition_targets<R: Read + Seek>(
    image: &mut R,
    len: u64,
    expanded: u64,
    devices: &[PathBuf],
    cancelled: &mut dyn FnMut() -> bool,
) -> std::result::Result<(), FlashError> {
    let mut control = FlashControl { cancelled, stopped: false, may_have_changed: false };
    let checked = (|| {
        ensure!(!devices.is_empty(), "no partition to write");
        let mut capacities = Vec::with_capacity(devices.len());
        for path in devices {
            control.checkpoint()?;
            let mut target = OpenOptions::new().read(true).write(true).open(path).with_context(|| format!("open {}", path.display()))?;
            let capacity = target.seek(SeekFrom::End(0)).with_context(|| format!("find the size of {}", path.display()))?;
            ensure!(expanded <= capacity, "{} holds {capacity} bytes, less than the expanded image's {expanded}", path.display());
            capacities.push(capacity);
        }
        let capacity = capacities[0];
        ensure!(capacities.iter().all(|size| *size == capacity), "the partition differs in size between slots");
        // Only a short relocation gap can fail the footer capacity gate.
        // Reconstruct a sparse tail only in this uncommon case; normal targets
        // do not incur another full source scan here.
        if expanded >= FOOTER_LEN && expanded < capacity && capacity - expanded < FOOTER_LEN {
            let mut footer = [0u8; FOOTER_LEN as usize];
            if let Some(plan) = source_plan(image, len, &mut control)? {
                let mut source = plan.reader(image);
                source.seek(SeekFrom::Start(expanded - FOOTER_LEN))?;
                source.read_exact(&mut footer).context("read the expanded image's end")?;
            } else {
                image.seek(SeekFrom::Start(expanded - FOOTER_LEN)).context("seek to the image's end")?;
                image.read_exact(&mut footer).context("read the image's end")?;
            }
            ensure!(!footer.starts_with(FOOTER_MAGIC), "moving the AVB footer needs at least 64 bytes beyond the retained image");
        }
        control.checkpoint()
    })();
    checked.map_err(|error| FlashError { may_have_changed: false, cancelled: control.stopped, error })
}

/// A flash failure reports whether any destination may already have changed.
#[derive(Debug)]
pub struct FlashError {
    pub may_have_changed: bool,
    pub cancelled: bool,
    error: anyhow::Error,
}

impl std::fmt::Display for FlashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; may_have_changed={}; cancelled={}", self.error, self.may_have_changed, self.cancelled)
    }
}

impl std::error::Error for FlashError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

/// Flash through the same writer as `flash`, with observable cancellation.
pub fn flash_controlled<R: Read + Seek>(
    kind: ImageKind,
    image: &mut R,
    len: u64,
    devices: &[PathBuf],
    progress: &mut dyn FnMut(u64, u64),
    cancelled: &mut dyn FnMut() -> bool,
) -> std::result::Result<(), FlashError> {
    flash_with_control(image, len, devices, progress, matches!(kind, ImageKind::Filesystem(_)), cancelled)
}

struct FlashControl<'a> {
    cancelled: &'a mut dyn FnMut() -> bool,
    stopped: bool,
    may_have_changed: bool,
}

impl FlashControl<'_> {
    fn checkpoint(&mut self) -> Result<()> {
        if (self.cancelled)() {
            self.stopped = true;
            bail!("image flashing was cancelled");
        }
        Ok(())
    }
}

fn flash_with_control<R: Read + Seek>(
    image: &mut R,
    len: u64,
    devices: &[PathBuf],
    progress: &mut dyn FnMut(u64, u64),
    filesystem: bool,
    cancelled: &mut dyn FnMut() -> bool,
) -> std::result::Result<(), FlashError> {
    let mut control = FlashControl { cancelled, stopped: false, may_have_changed: false };
    flash_image(image, len, devices, progress, filesystem, &mut control).map_err(|error| FlashError { may_have_changed: control.may_have_changed, cancelled: control.stopped, error })
}

/// Write `len` bytes of `image` to all of `devices` in one pass, then read
/// each back and compare. A signed image smaller than its partition gets
/// its footer moved to the partition's end, with zeros between, as
/// fastboot does. `progress` hears the bytes written and read back so far,
/// of all.
pub fn flash<R: Read + Seek>(image: &mut R, len: u64, devices: &[PathBuf], progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
    flash_with_control(image, len, devices, progress, false, &mut || false).map_err(Into::into)
}

fn flash_image<R: Read + Seek>(image: &mut R, len: u64, devices: &[PathBuf], progress: &mut dyn FnMut(u64, u64), filesystem: bool, control: &mut FlashControl<'_>) -> Result<()> {
    control.checkpoint()?;
    if let Some(plan) = source_plan(image, len, control)? {
        let size = plan.size;
        let ranges: Vec<_> = plan.segments.iter().filter(|s| !matches!(s.source, crate::sparse::Source::Skip)).map(|s| (s.at, s.len)).collect();
        return flash_raw(&mut plan.reader(image), size, &ranges, devices, progress, filesystem, control);
    }
    flash_raw(image, len, &[(0, len)], devices, progress, filesystem, control)
}

fn source_plan<R: Read + Seek>(image: &mut R, len: u64, control: &mut FlashControl<'_>) -> Result<Option<crate::sparse::Plan>> {
    let actual = image.seek(SeekFrom::End(0)).context("find the image's encoded size")?;
    ensure!(len != 0 && actual == len, "the image declares {len} encoded bytes but holds {actual}");
    image.seek(SeekFrom::Start(0)).context("rewind the image")?;
    let mut magic = Vec::with_capacity(4);
    (&mut *image).take(4).read_to_end(&mut magic).context("read the image magic")?;
    if magic == crate::sparse::MAGIC {
        return crate::sparse::Plan::parse_checked(image, &mut || control.checkpoint()).map(Some);
    }
    image.seek(SeekFrom::Start(0)).context("rewind the raw image for validation")?;
    let mut checked = 0u64;
    let mut buf = vec![0u8; CHUNK];
    while checked < len {
        control.checkpoint()?;
        let n = (len - checked).min(buf.len() as u64) as usize;
        image.read_exact(&mut buf[..n]).context("validate the complete raw image before writing")?;
        checked += n as u64;
    }
    Ok(None)
}

/// Write a filesystem image without relocating its AVB footer.
pub fn flash_filesystem<R: Read + Seek>(image: &mut R, len: u64, devices: &[PathBuf], progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
    flash_with_control(image, len, devices, progress, true, &mut || false).map_err(Into::into)
}

fn flash_raw<R: Read + Seek>(image: &mut R, len: u64, ranges: &[(u64, u64)], devices: &[PathBuf], progress: &mut dyn FnMut(u64, u64), filesystem: bool, control: &mut FlashControl<'_>) -> Result<()> {
    control.checkpoint()?;
    ensure!(!devices.is_empty(), "no partition to write");
    let mut outs = Vec::with_capacity(devices.len());
    for path in devices {
        let mut f = OpenOptions::new().read(true).write(true).open(path).with_context(|| format!("open {}", path.display()))?;
        let size = f.seek(SeekFrom::End(0)).with_context(|| format!("find the size of {}", path.display()))?;
        f.seek(SeekFrom::Start(0)).with_context(|| format!("rewind {}", path.display()))?;
        outs.push((path, f, size));
    }
    let size = outs.iter().map(|(_, _, size)| *size).min().expect("nonempty destinations");
    ensure!(filesystem || outs.iter().all(|(_, _, s)| *s == size), "the partition differs in size between slots");
    for (path, _, capacity) in &outs {
        ensure!(len <= *capacity, "the image is {len} bytes, more than the {capacity} {} holds", path.display());
    }

    let mut footer = [0u8; FOOTER_LEN as usize];
    let moved = !filesystem && len >= FOOTER_LEN && len < size && {
        image.seek(SeekFrom::Start(len - FOOTER_LEN)).context("seek to the image's end")?;
        image.read_exact(&mut footer).context("read the image's end")?;
        footer.starts_with(FOOTER_MAGIC)
    };
    image.seek(SeekFrom::Start(0)).context("rewind the image")?;
    let gap = if moved { size.checked_sub(len).and_then(|slack| slack.checked_sub(FOOTER_LEN)).context("moving the AVB footer needs at least 64 bytes beyond the retained image")? } else { 0 };
    let tail: &[u8] = if moved { &footer } else { &[] };
    let mut verify = ranges.to_vec();
    if moved {
        verify.push((len, gap + FOOTER_LEN));
    }
    let bytes = verify.iter().try_fold(0u64, |sum, &(_, n)| sum.checked_add(n).context("image write size overflow"))?;
    let total = bytes.checked_mul(outs.len() as u64).and_then(|n| n.checked_mul(2)).context("image progress size overflow")?;
    let mut buf = vec![0u8; CHUNK];
    let mut written = Sha256::new();
    let mut done = 0;
    for &(at, length) in &verify {
        control.checkpoint()?;
        // Seek over DONT_CARE instead of reading a potentially enormous zero
        // stream. Each range still uses the same raw/AVB writer below.
        image.seek(SeekFrom::Start(at)).context("seek to the image's write range")?;
        let mut source = (&mut *image).take(len.saturating_sub(at)).chain(io::repeat(0).take(gap)).chain(tail);
        for (path, f, _) in &mut outs {
            f.seek(SeekFrom::Start(at)).with_context(|| format!("seek to the write range on {}", path.display()))?;
        }
        let mut left = length;
        while left != 0 {
            control.checkpoint()?;
            let n = left.min(CHUNK as u64) as usize;
            source.read_exact(&mut buf[..n]).context("read the image")?;
            written.update(&buf[..n]);
            for (path, f, _) in &mut outs {
                control.checkpoint()?;
                // A write can fail after transferring a prefix. Mark it before
                // the syscall, rather than only after successful progress.
                control.may_have_changed = true;
                f.write_all(&buf[..n]).with_context(|| format!("write {}", path.display()))?;
                done += n as u64;
                progress(done, total);
            }
            left -= n as u64;
        }
    }
    let written = written.finalize();
    for (path, f, _) in &mut outs {
        control.checkpoint()?;
        f.sync_all().with_context(|| format!("flush {}", path.display()))?;
        control.checkpoint()?;
        drop_cache(f).with_context(|| format!("drop the cached pages of {}", path.display()))?;
    }
    for (path, f, _) in &mut outs {
        control.checkpoint()?;
        let mut back = Sha256::new();
        for &(at, length) in &verify {
            f.seek(SeekFrom::Start(at)).with_context(|| format!("seek to the readback range on {}", path.display()))?;
            let mut left = length;
            while left != 0 {
                control.checkpoint()?;
                let n = left.min(CHUNK as u64) as usize;
                f.read_exact(&mut buf[..n]).with_context(|| format!("read back {}", path.display()))?;
                back.update(&buf[..n]);
                left -= n as u64;
                done += n as u64;
                progress(done, total);
            }
        }
        control.checkpoint()?;
        ensure!(back.finalize() == written, "{} reads back different from what was written", path.display());
    }
    Ok(())
}

pub(crate) use skyward_block::drop_cache;

/// Images made up for the tests here and in the modules that look into
/// partitions.
#[cfg(test)]
pub(crate) mod samples {
    use super::*;
    use abootimg_oxide::{HeaderV3, OsVersionPatch};

    /// A version 4 boot image with a kernel of `kernel` bytes and `ramdisk`
    /// as its ramdisk, each padded to the page.
    pub fn boot_image(kernel: u32, ramdisk: &[u8]) -> Vec<u8> {
        let header = Header::V3(HeaderV3 {
            kernel_size: kernel,
            ramdisk_size: ramdisk.len() as u32,
            osversionpatch: OsVersionPatch(0),
            cmdline: Box::new([0; 1536]),
            v4_signature_size: Some(0),
        });
        let mut out = Vec::new();
        header.write(&mut out).unwrap();
        out.resize(4096, 0);
        out.resize(4096 + (kernel as usize).div_ceil(4096) * 4096, 0x4b);
        out.extend_from_slice(ramdisk);
        out.resize(out.len().div_ceil(4096) * 4096, 0);
        out
    }

    /// A newc archive of empty files named `names`.
    pub fn archive(names: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for name in names {
            out = cpio::NewcBuilder::new(name).mode(0o100644).write(out, 0).finish().unwrap();
        }
        cpio::newc::trailer(out).unwrap()
    }

    pub use skyward_bootimg::lz4_legacy;

    /// A recovery image, Skyward's or the stock one it is packed on.
    pub fn recovery(skyward: bool) -> Vec<u8> {
        let mut names = vec!["init", "system/bin/recovery", "prop.default"];
        if skyward {
            names.extend(["skyward", "skyward/device.toml", "skyward/MiSansVF.ttf"]);
        }
        boot_image(0, &lz4_legacy(&archive(&names)))
    }

    /// Skyward's recovery for the phone `codename` names, its device
    /// configuration naming it.
    pub fn skyward_for(codename: &str) -> Vec<u8> {
        let config = format!("[device]\ncodename = \"{codename}\"\n");
        let mut out = Vec::new();
        for (name, data) in [("init", &b""[..]), ("system/bin/recovery", b""), ("skyward/device.toml", config.as_bytes())] {
            let mut entry = cpio::NewcBuilder::new(name).mode(0o100644).write(out, data.len() as u32);
            entry.write_all(data).unwrap();
            out = entry.finish().unwrap();
        }
        boot_image(0, &lz4_legacy(&cpio::newc::trailer(out).unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::samples::{archive, boot_image, lz4_legacy, recovery, skyward_for};
    use super::*;
    use abootimg_oxide::binrw::BinWrite;
    use abootimg_oxide::VendorHeaderV4;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        w.write_all(data).unwrap();
        w.finish().unwrap()
    }

    fn kind_of(image: &[u8]) -> Result<Option<ImageKind>> {
        detect(&mut Cursor::new(image), &image[..image.len().min(4096)])
    }

    #[test]
    fn boot_images_go_where_what_they_carry_fits() {
        let recovery = archive(&["init", "system", "system/bin", "system/bin/recovery", "sbin"]);
        let generic = archive(&["init", "first_stage_ramdisk", "system/bin/snapuserd"]);

        let kind = kind_of(&boot_image(0, &lz4_legacy(&recovery))).unwrap().unwrap();
        assert_eq!(kind, ImageKind::Boot { kernel: false, ramdisk: Ramdisk::Recovery });
        assert_eq!(kind.partitions(), ["recovery"]);
        let kind = kind_of(&boot_image(0, &gzip(&generic))).unwrap().unwrap();
        assert_eq!(kind, ImageKind::Boot { kernel: false, ramdisk: Ramdisk::Generic });
        assert_eq!(kind.partitions(), ["init_boot"]);
        let kind = kind_of(&boot_image(5000, &recovery)).unwrap().unwrap();
        assert_eq!(kind.partitions(), ["recovery", "boot"]);
        let kind = kind_of(&boot_image(5000, &lz4_legacy(&generic))).unwrap().unwrap();
        assert_eq!(kind, ImageKind::Boot { kernel: true, ramdisk: Ramdisk::Generic });
        assert_eq!(kind.partitions(), ["boot"]);
        assert_eq!(kind_of(&boot_image(5000, &[])).unwrap(), Some(ImageKind::Boot { kernel: true, ramdisk: Ramdisk::None }));

        assert!(kind_of(&boot_image(0, &[])).is_err());
        assert!(kind_of(&boot_image(0, b"BZh91AY&SY")).is_err(), "a ramdisk packed some other way");
        assert!(kind_of(b"ANDROID!").is_err());
    }

    #[test]
    fn skyward_is_told_from_the_stock_recovery_it_is_packed_on() {
        assert!(is_skyward(&mut Cursor::new(recovery(true))).unwrap());
        assert!(!is_skyward(&mut Cursor::new(recovery(false))).unwrap());
        assert!(!is_skyward(&mut Cursor::new(boot_image(5000, &[]))).unwrap(), "a boot image with no ramdisk");
        assert!(!is_skyward(&mut Cursor::new(boot_image(0, b"\xfd7zXZ\0"))).unwrap(), "a ramdisk packed as Skyward never packs it");
        assert!(!is_skyward(&mut Cursor::new(vec![0u8; 8192])).unwrap(), "an erased partition");
    }

    #[test]
    fn skyward_carries_its_device_configuration() {
        let config = device_config(&mut Cursor::new(skyward_for("ishtar"))).unwrap().expect("Skyward carries one");
        assert_eq!(config, b"[device]\ncodename = \"ishtar\"\n");
        assert!(is_skyward(&mut Cursor::new(skyward_for("ishtar"))).unwrap());
        assert_eq!(device_config(&mut Cursor::new(recovery(false))).unwrap(), None);
    }

    #[test]
    fn raw_ext4_is_identified_from_content() {
        let mut image = vec![0u8; 4096];
        image[1080..1082].copy_from_slice(&[0x53, 0xef]);
        assert_eq!(kind_of(&image).unwrap(), Some(ImageKind::Filesystem(Filesystem::Ext4)), "a raw ext4 image must be offered for explicit confirmation");
    }

    #[test]
    fn raw_erofs_and_f2fs_are_identified_from_content() {
        for (magic, kind) in [(0xe0f5_e1e2u32, Filesystem::Erofs), (0xf2f5_2010, Filesystem::F2fs)] {
            let mut image = vec![0u8; 4096];
            image[1024..1028].copy_from_slice(&magic.to_le_bytes());
            assert_eq!(kind_of(&image).unwrap(), Some(ImageKind::Filesystem(kind)));
        }
        assert_eq!(kind_of(&[0u8; 4096]).unwrap(), Some(ImageKind::Other), "unknown bytes are retained for an unsupported-choice explanation");
    }

    fn sparse_raw(data: &[u8], block_size: u32) -> Vec<u8> {
        assert_eq!(data.len() % block_size as usize, 0);
        let blocks = (data.len() / block_size as usize) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&0xed26_ff3au32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&28u16.to_le_bytes());
        out.extend_from_slice(&12u16.to_le_bytes());
        out.extend_from_slice(&block_size.to_le_bytes());
        out.extend_from_slice(&blocks.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0xcac1u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&blocks.to_le_bytes());
        out.extend_from_slice(&(12u32 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn sparse_ext4_is_identified_by_expanded_content() {
        let mut raw = vec![0u8; 4096];
        raw[1080..1082].copy_from_slice(&[0x53, 0xef]);
        let sparse = sparse_raw(&raw, 4096);
        assert_eq!(kind_of(&sparse).unwrap(), Some(ImageKind::Filesystem(Filesystem::Ext4)));
        assert_eq!(kind_of(&sparse_raw(&[0u8; 4096], 4096)).unwrap(), Some(ImageKind::Other));
    }

    #[test]
    fn raw_and_sparse_super_are_recognized_but_not_selectable() {
        let mut raw = vec![0u8; 8192];
        raw[4096..4100].copy_from_slice(b"gDla");
        let sparse = sparse_raw(&raw, 4096);
        for bytes in [&raw, &sparse] {
            let image = open(&mut Cursor::new(bytes), bytes.len() as u64).unwrap();
            assert_eq!(image.kind, ImageKind::Super);
            assert_eq!(image.layout.size, 8192);
            let target = ImageTarget { name: "super".into(), slots: Vec::new(), shared: true, logical: false, unavailable: false };
            assert_eq!(target.blocked(image.kind), Some(TargetBlock::UnsupportedKind));
            assert!(target.partition(image.kind).is_none());
        }
    }

    #[test]
    fn other_images_are_told_by_their_magic() {
        let vendor = VendorHeader {
            page_size: 4096,
            kernel_addr: 0,
            ramdisk_addr: 0,
            vendor_ramdisk_size: 0,
            cmdline: Box::new([0; 2048]),
            tags_addr: 0,
            board_name: [0; 16],
            dtb_size: 0,
            dtb_addr: 0,
            v4: Some(VendorHeaderV4 {
                vendor_ramdisk_table_size: 0,
                vendor_ramdisk_table_entry_num: 0,
                vendor_ramdisk_table_entry_size: 0,
                bootconfig_size: 0,
            }),
        };
        let mut bytes = Cursor::new(Vec::new());
        vendor.write(&mut bytes).unwrap();
        assert_eq!(kind_of(bytes.get_ref()).unwrap(), Some(ImageKind::VendorBoot));
        assert_eq!(kind_of(&[0xd7, 0xb7, 0xab, 0x1e, 0, 0, 0, 0x40]).unwrap(), Some(ImageKind::Dtbo));
        assert_eq!(kind_of(b"AVB0\0\0\0\x01").unwrap(), Some(ImageKind::Vbmeta));
        assert!(kind_of(b"\x3a\xff\x26\xed sparse").is_err(), "a sparse magic with a truncated header is malformed");
    }

    #[test]
    fn only_partitions_the_phone_has_in_both_slots_are_offered() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["boot_a", "boot_b", "recovery_a", "recovery_b", "init_boot_a", "init_boot_b", "vbmeta_a", "vbmeta_b", "vbmeta_system_a"] {
            std::fs::File::create(dir.path().join(name)).unwrap();
        }
        let both = ImageKind::Boot { kernel: true, ramdisk: Ramdisk::Recovery };
        assert_eq!(partitions(both, dir.path()).unwrap(), ["recovery", "boot"]);
        assert_eq!(partitions(ImageKind::Vbmeta, dir.path()).unwrap(), ["vbmeta"]);
        assert!(partitions(ImageKind::Dtbo, dir.path()).unwrap().is_empty());
    }

    #[test]
    fn filesystem_choices_join_existing_slots_without_mapping_or_unsafe_names() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["odm_a", "vendor_a", "vendor_b", "userdata_a", "userdata_b"] {
            std::fs::File::create(dir.path().join(name)).unwrap();
        }
        let logical_a = ["system", "product", "super", "metadata"].map(str::to_string);
        let logical_b = ["system", "odm", "super", "metadata"].map(str::to_string);
        assert_eq!(filesystem_partitions(dir.path(), &logical_a, &logical_b).unwrap(), ["system", "vendor", "odm"]);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 5, "choice enumeration leaves the directory untouched");
        assert_eq!(filesystem_partitions(dir.path(), &[], &[]).unwrap(), ["vendor"]);
    }

    /// A partition of `size` bytes filled with 0xAA, so untouched bytes
    /// show.
    fn partition(dir: &Path, name: &str, size: usize) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, vec![0xaa; size]).unwrap();
        path
    }

    fn flash_all(image: &[u8], devices: &[PathBuf]) -> Result<Vec<(u64, u64)>> {
        let mut seen = Vec::new();
        flash(&mut Cursor::new(image), image.len() as u64, devices, &mut |done, total| seen.push((done, total)))?;
        Ok(seen)
    }

    #[test]
    fn sparse_raw_payload_is_expanded_before_flash_and_readback() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "dtbo_a", 8192), partition(dir.path(), "dtbo_b", 8192)];
        let raw: Vec<_> = (0..4096).map(|n| (n % 251) as u8).collect();
        let sparse = sparse_raw(&raw, 4096);
        let seen = flash_all(&sparse, &slots).unwrap();
        for slot in &slots {
            let got = std::fs::read(slot).unwrap();
            assert_eq!(&got[..4096], &raw);
            assert!(got[4096..].iter().all(|&b| b == 0xaa));
        }
        assert_eq!(seen.last(), Some(&(16_384, 16_384)), "progress counts expanded bytes, not the transport headers");
    }

    fn sparse_mixed() -> (Vec<u8>, Vec<u8>) {
        let raw: Vec<_> = (0..4096).map(|n| (n % 251) as u8).collect();
        let mut out = sparse_raw(&raw, 4096);
        out[16..20].copy_from_slice(&3u32.to_le_bytes());
        out[20..24].copy_from_slice(&4u32.to_le_bytes());
        let mut expected = raw;
        for (kind, blocks, payload) in [(0xcac2u16, 1u32, &[0x12, 0x34, 0x56, 0x78][..]), (0xcac3, 1, &[][..])] {
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&blocks.to_le_bytes());
            out.extend_from_slice(&(12 + payload.len() as u32).to_le_bytes());
            out.extend_from_slice(payload);
        }
        for _ in 0..1024 {
            expected.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        }
        expected.resize(12_288, 0);
        // Independent CRC fixture, not the production flate2 adapter.
        let mut crc = !0u32;
        for &byte in &expected {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        let crc = !crc;
        out[24..28].copy_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&0xcac4u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        (out, expected)
    }

    #[test]
    fn expanded_capacity_requires_a_complete_valid_source_without_targets() {
        let (encoded, _) = sparse_mixed();
        assert_eq!(expanded_size(&mut Cursor::new(&encoded), encoded.len() as u64).unwrap(), 12_288, "capacity uses the sparse output, not transport bytes");
        let raw = vec![0x31; 4096];
        assert_eq!(expanded_size(&mut Cursor::new(&raw), 4096).unwrap(), 4096);
        let mut bad = encoded.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0x80;
        assert!(expanded_size(&mut Cursor::new(&bad), bad.len() as u64).is_err(), "preflight checks terminal CRC before mapping");
        assert!(expanded_size(&mut Cursor::new(&raw), 8192).is_err(), "a declared raw size is not evidence of complete input");
    }

    #[test]
    fn cancellation_before_writing_leaves_every_target_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 8192), partition(dir.path(), "system_b", 8192)];
        let image = vec![0x31; 4096];
        let mut seen = Vec::new();
        let error = flash_controlled(ImageKind::Filesystem(Filesystem::Ext4), &mut Cursor::new(&image), image.len() as u64, &slots, &mut |done, total| seen.push((done, total)), &mut || true).unwrap_err();
        assert!(error.cancelled);
        assert!(!error.may_have_changed);
        assert!(seen.is_empty());
        for slot in &slots {
            assert!(std::fs::read(slot).unwrap().iter().all(|&b| b == 0xaa));
        }
    }

    #[test]
    fn cancellation_after_a_write_reports_possible_changes_and_stops_other_slots() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 8192), partition(dir.path(), "system_b", 8192)];
        let image = vec![0x31; 4096];
        let stop = std::cell::Cell::new(false);
        let error = flash_controlled(
            ImageKind::Filesystem(Filesystem::Ext4),
            &mut Cursor::new(&image),
            image.len() as u64,
            &slots,
            &mut |_, _| stop.set(true),
            &mut || stop.get(),
        ).unwrap_err();
        assert!(error.cancelled);
        assert!(error.may_have_changed);
        assert_eq!(&std::fs::read(&slots[0]).unwrap()[..4096], &image);
        assert!(std::fs::read(&slots[1]).unwrap().iter().all(|&b| b == 0xaa), "cancellation stops before the next slot's write");
    }

    #[test]
    fn controlled_flash_reports_readback_changes_and_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 8192)];
        let image = vec![0x31; 4096];
        let mut changed = false;
        let error = flash_controlled(
            ImageKind::Filesystem(Filesystem::Ext4), &mut Cursor::new(&image), 4096, &slots,
            &mut |done, total| {
                if !changed && done == total / 2 {
                    let mut target = OpenOptions::new().write(true).open(&slots[0]).unwrap();
                    target.write_all(&[0x32]).unwrap();
                    changed = true;
                }
            },
            &mut || false,
        ).unwrap_err();
        assert!(error.may_have_changed && !error.cancelled);
        assert!(error.to_string().contains("reads back different"));

        let stop = std::cell::Cell::new(false);
        let error = flash_controlled(
            ImageKind::Filesystem(Filesystem::Ext4), &mut Cursor::new(&image), 4096, &slots,
            &mut |done, total| stop.set(done > total / 2), &mut || stop.get(),
        ).unwrap_err();
        assert!(error.may_have_changed && error.cancelled, "cancellation during readback is not an unwritten outcome");
        assert_eq!(&std::fs::read(&slots[0]).unwrap()[..4096], &image);
    }

    #[test]
    fn controlled_capacity_failure_is_unwritten_for_every_slot() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 8192), partition(dir.path(), "system_b", 2048)];
        let image = vec![0x31; 4096];
        let error = flash_controlled(ImageKind::Filesystem(Filesystem::Ext4), &mut Cursor::new(&image), 4096, &slots, &mut |_, _| {}, &mut || false).unwrap_err();
        assert!(!error.may_have_changed && !error.cancelled);
        for slot in &slots {
            assert!(std::fs::read(slot).unwrap().iter().all(|&b| b == 0xaa));
        }
    }

    struct CancellingSource<'a> {
        inner: Cursor<Vec<u8>>,
        stop: &'a std::cell::Cell<bool>,
        read: usize,
    }

    impl Read for CancellingSource<'_> {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            if self.stop.get() {
                return Err(io::Error::other("input read after cancellation"));
            }
            let n = self.inner.read(into)?;
            self.read += n;
            if self.read > 1024 {
                self.stop.set(true);
            }
            Ok(n)
        }
    }

    impl Seek for CancellingSource<'_> {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            self.inner.seek(from)
        }
    }

    #[test]
    fn cancellation_during_sparse_preflight_is_unwritten_and_stops_reading() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 16_384)];
        let (encoded, _) = sparse_mixed();
        let len = encoded.len() as u64;
        let stop = std::cell::Cell::new(false);
        let mut input = CancellingSource { inner: Cursor::new(encoded), stop: &stop, read: 0 };
        let error = flash_controlled(ImageKind::Filesystem(Filesystem::Ext4), &mut input, len, &slots, &mut |_, _| {}, &mut || stop.get()).unwrap_err();
        assert!(error.cancelled && !error.may_have_changed, "preflight stops at cancellation, not a later source error: {error:#}");
        assert!(std::fs::read(&slots[0]).unwrap().iter().all(|&b| b == 0xaa));
    }

    #[test]
    fn mixed_sparse_chunks_preserve_dont_care_and_verify_every_written_range() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "dtbo_a", 16_384), partition(dir.path(), "dtbo_b", 16_384)];
        let (image, expected) = sparse_mixed();
        let seen = flash_all(&image, &slots).unwrap();
        for slot in &slots {
            let got = std::fs::read(slot).unwrap();
            assert_eq!(&got[..8192], &expected[..8192]);
            assert!(got[8192..].iter().all(|&b| b == 0xaa), "DONT_CARE and unsigned partition tail remain unchanged");
        }
        assert_eq!(seen.last(), Some(&(32_768, 32_768)), "all RAW/FILL bytes are written and read back on both slots");
    }

    #[test]
    fn sparse_middle_holes_preserve_offsets_and_verify_later_payload() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 20_480), partition(dir.path(), "system_b", 20_480)];
        let raw = vec![0x31; 4096];
        let mut encoded = sparse_raw(&raw, 4096);
        encoded[16..20].copy_from_slice(&4u32.to_le_bytes());
        encoded[20..24].copy_from_slice(&3u32.to_le_bytes());
        for (kind, blocks, payload) in [(0xcac3u16, 2u32, &[][..]), (0xcac2, 1, &[0x12, 0x34, 0x56, 0x78][..])] {
            encoded.extend_from_slice(&kind.to_le_bytes());
            encoded.extend_from_slice(&0u16.to_le_bytes());
            encoded.extend_from_slice(&blocks.to_le_bytes());
            encoded.extend_from_slice(&(12 + payload.len() as u32).to_le_bytes());
            encoded.extend_from_slice(payload);
        }
        let mut seen = Vec::new();
        flash_filesystem(&mut Cursor::new(&encoded), encoded.len() as u64, &slots, &mut |done, total| seen.push((done, total))).unwrap();
        let expected_fill = [0x12, 0x34, 0x56, 0x78].repeat(1024);
        for slot in &slots {
            let got = std::fs::read(slot).unwrap();
            assert_eq!(&got[..4096], &raw);
            assert!(got[4096..12_288].iter().all(|&byte| byte == 0xaa), "middle DONT_CARE stays untouched");
            assert_eq!(&got[12_288..16_384], &expected_fill, "later payload retains its expanded offset");
            assert!(got[16_384..].iter().all(|&byte| byte == 0xaa));
        }
        assert_eq!(seen.last(), Some(&(32_768, 32_768)), "only written ranges contribute to complete write/readback progress");
    }

    struct ShortReads<R> {
        inner: R,
        maximum: usize,
    }

    impl<R: Read> Read for ShortReads<R> {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            let n = into.len().min(self.maximum);
            self.inner.read(&mut into[..n])
        }
    }

    impl<R: Seek> Seek for ShortReads<R> {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            self.inner.seek(from)
        }
    }

    #[test]
    fn sparse_magic_and_payload_tolerate_short_reads() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "dtbo_a", 8192)];
        let raw: Vec<_> = (0..4096).map(|n| (n % 251) as u8).collect();
        let encoded = sparse_raw(&raw, 4096);
        let mut input = ShortReads { inner: Cursor::new(&encoded), maximum: 1 };
        flash(&mut input, encoded.len() as u64, &slots, &mut |_, _| {}).unwrap();
        let got = std::fs::read(&slots[0]).unwrap();
        assert_eq!(&got[..raw.len()], &raw);
        assert!(got[raw.len()..].iter().all(|&b| b == 0xaa));
    }

    #[test]
    fn truncated_raw_source_fails_before_any_slot_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let declared = 2 * CHUNK + 10;
        let slots = [partition(dir.path(), "dtbo_a", declared), partition(dir.path(), "dtbo_b", declared)];
        let raw = vec![0x31; CHUNK + 5];
        let mut progress = Vec::new();
        let result = flash(&mut Cursor::new(&raw), declared as u64, &slots, &mut |done, total| progress.push((done, total)));
        assert!(result.is_err(), "the declared source length exceeds its readable bytes");
        for slot in &slots {
            assert!(std::fs::read(slot).unwrap().iter().all(|&b| b == 0xaa), "no slot is changed by a truncated input");
        }
        assert!(progress.is_empty(), "source preflight fails before write progress");
    }

    #[test]
    fn an_unsigned_image_leaves_the_rest_of_the_partition_alone() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "dtbo_a", 3 << 20), partition(dir.path(), "dtbo_b", 3 << 20)];
        let image: Vec<u8> = (0..(1 << 20) + 300).map(|i| (i % 251) as u8).collect();
        let seen = flash_all(&image, &slots).unwrap();
        for slot in &slots {
            let got = std::fs::read(slot).unwrap();
            assert_eq!(&got[..image.len()], &image[..]);
            assert!(got[image.len()..].iter().all(|&b| b == 0xaa));
        }
        let total = image.len() as u64 * 4;
        assert_eq!(seen.last(), Some(&(total, total)));
        assert!(seen.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn a_signed_image_has_its_footer_moved_to_the_partition_end() {
        let dir = tempfile::tempdir().unwrap();
        let size = 2 << 20;
        let slots = [partition(dir.path(), "boot_a", size)];
        let mut image = vec![0x11u8; 100_000];
        let mut footer = b"AVBf".to_vec();
        footer.resize(FOOTER_LEN as usize, 0x22);
        image.extend_from_slice(&footer);
        flash_all(&image, &slots).unwrap();
        let got = std::fs::read(&slots[0]).unwrap();
        assert_eq!(&got[..image.len()], &image[..]);
        assert!(got[image.len()..size - 64].iter().all(|&b| b == 0));
        assert_eq!(&got[size - 64..], &footer[..]);
    }

    #[test]
    fn a_signed_image_with_too_little_footer_slack_errors_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let mut image = vec![0x11; 4096 - 64];
        image.extend_from_slice(b"AVBf");
        image.resize(4096, 0x22);
        let slots = [partition(dir.path(), "boot_a", image.len() + 32)];
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| flash_all(&image, &slots)));
        assert!(result.is_ok(), "footer capacity arithmetic must produce an error, not panic");
        assert!(result.unwrap().is_err(), "moving a retained footer needs 64 bytes of slack");
        assert!(std::fs::read(&slots[0]).unwrap().iter().all(|&b| b == 0xaa));
    }

    #[test]
    fn a_filesystem_footer_stays_at_its_original_offset() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 8192)];
        let mut image = vec![0x11; 4096 - 64];
        image[1080..1082].copy_from_slice(&[0x53, 0xef]);
        image.extend_from_slice(b"AVBf");
        image.resize(4096, 0x22);
        flash_filesystem(&mut Cursor::new(&image), image.len() as u64, &slots, &mut |_, _| {}).unwrap();
        let got = std::fs::read(&slots[0]).unwrap();
        assert_eq!(&got[..image.len()], &image);
        assert!(got[image.len()..].iter().all(|&b| b == 0xaa), "filesystem AVB/footer is not relocated into the logical partition tail");
    }

    #[test]
    fn filesystem_slots_may_differ_in_size_when_each_fits() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 8192), partition(dir.path(), "system_b", 12_288)];
        let mut raw = vec![0x21; 4096];
        raw[1080..1082].copy_from_slice(&[0x53, 0xef]);
        flash_filesystem(&mut Cursor::new(&raw), raw.len() as u64, &slots, &mut |_, _| {}).unwrap();
        for slot in &slots {
            let got = std::fs::read(slot).unwrap();
            assert_eq!(&got[..raw.len()], &raw);
            assert!(got[raw.len()..].iter().all(|&b| b == 0xaa));
        }
    }

    #[test]
    fn sparse_layout_crc_and_expanded_capacity_fail_before_any_write() {
        let (valid, _) = sparse_mixed();
        let mut variants = Vec::new();
        let mut bad_crc = valid.clone();
        *bad_crc.last_mut().unwrap() ^= 1;
        variants.push(("CRC chunk", bad_crc));
        let mut bad_header_crc = valid.clone();
        bad_header_crc[24] ^= 1;
        variants.push(("header checksum", bad_header_crc));
        let mut bad_type = valid.clone();
        bad_type[28..30].copy_from_slice(&0xcaffu16.to_le_bytes());
        variants.push(("unknown chunk", bad_type));
        let mut bad_output = valid.clone();
        bad_output[16..20].copy_from_slice(&2u32.to_le_bytes());
        variants.push(("expanded boundary", bad_output));
        let mut bad_size = valid.clone();
        bad_size[36..40].copy_from_slice(&16u32.to_le_bytes());
        variants.push(("RAW size", bad_size));
        variants.push(("truncated payload", valid[..valid.len() - 5].to_vec()));
        let mut trailing = valid.clone();
        trailing.push(0);
        variants.push(("trailing data", trailing));
        variants.push(("expanded capacity", valid));
        for (case, input) in variants {
            let dir = tempfile::tempdir().unwrap();
            let second_size = if case == "expanded capacity" { 8192 } else { 16_384 };
            let slots = [partition(dir.path(), "system_a", 16_384), partition(dir.path(), "system_b", second_size)];
            let mut progress = Vec::new();
            let result = flash_filesystem(&mut Cursor::new(&input), input.len() as u64, &slots, &mut |done, total| progress.push((done, total)));
            assert!(result.is_err(), "{case}");
            assert!(progress.is_empty(), "{case} must fail before write progress");
            for slot in &slots {
                assert!(std::fs::read(slot).unwrap().iter().all(|&b| b == 0xaa), "{case} changed a destination");
            }
        }
    }

    #[test]
    fn an_image_the_size_of_its_partition_is_written_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "vbmeta_a", 8192)];
        let mut image = vec![0x33u8; 8192 - 64];
        image.extend_from_slice(b"AVBf");
        image.resize(8192, 0x44);
        flash_all(&image, &slots).unwrap();
        assert_eq!(std::fs::read(&slots[0]).unwrap(), image);
    }

    #[test]
    fn the_image_picker_keeps_incompatible_and_blocked_inventory_visible() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["boot", "boot_a", "boot_b", "dtbo_a", "super"] {
            std::fs::File::create(dir.path().join(name)).unwrap();
        }
        let logical = vec!["system".to_string()];
        let targets = target_inventory(dir.path(), &logical, &logical).unwrap();
        let boot = ImageKind::Boot { kernel: true, ramdisk: Ramdisk::Generic };
        let boot_target = targets.iter().find(|target| target.name == "boot").unwrap();
        assert!(boot_target.shared, "the shared alias remains visible in the inventory");
        assert_eq!(boot_target.partition(boot), Some(Target { name: "boot".into(), place: Place::Slotted }));
        let dtbo = targets.iter().find(|target| target.name == "dtbo").unwrap();
        assert_eq!(dtbo.blocked(boot), Some(TargetBlock::IncompatibleKind));
        assert_eq!(dtbo.blocked_reason(boot), Some("image kind does not match this partition"));
        assert_eq!(dtbo.blocked(ImageKind::Dtbo), Some(TargetBlock::MissingSlots));
        let super_target = targets.iter().find(|target| target.name == "super").unwrap();
        assert_eq!(super_target.blocked(ImageKind::Super), Some(TargetBlock::UnsupportedKind));
        let system = targets.iter().find(|target| target.name == "system").unwrap();
        assert_eq!(system.partition(ImageKind::Filesystem(Filesystem::Ext4)), Some(Target { name: "system".into(), place: Place::Logical }));
        assert_eq!(targets.len(), 4, "all discovered names remain in the inventory");
    }


    #[test]
    fn disabled_logical_metadata_stays_visible_but_never_selectable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::File::create(dir.path().join("odm_a")).unwrap();
        std::fs::File::create(dir.path().join("odm_b")).unwrap();
        let a = vec![("odm".to_string(), false), ("odm-cow".to_string(), false)];
        let b = vec![("odm".to_string(), false)];
        let targets = target_inventory_with_status(dir.path(), &a, &b).unwrap();
        let odm = targets.iter().find(|target| target.name == "odm").unwrap();
        assert!(odm.unavailable, "false LP metadata must dominate a same-name by-name entry");
        assert!(odm.partition(ImageKind::Filesystem(Filesystem::Ext4)).is_none());
        let cow = targets.iter().find(|target| target.name == "odm-cow").unwrap();
        assert!(cow.unavailable);
        assert!(cow.partition(ImageKind::Filesystem(Filesystem::Ext4)).is_none());
    }

    #[test]
    fn an_image_larger_than_its_partition_is_refused_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "dtbo_a", 4096)];
        let err = flash_all(&[1u8; 4097], &slots).unwrap_err();
        assert!(err.to_string().contains("4097"), "{err}");
        assert!(std::fs::read(&slots[0]).unwrap().iter().all(|&b| b == 0xaa));
    }
}
