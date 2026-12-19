//! Linux x86-64 amdgpu boundary for clients and diagnostics (unsafe/td-gpu.md).
use super::{desktop, render, Chip, Device, Error, Image, Pass, Result, BASE, IB, PAGE, SLOT};
use std::fs::File;
use std::mem::size_of_val;
use std::ops::Range;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::time::{Duration, Instant};
use td_gpu::client::{Layout, Submission, WORDS};

#[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
compile_error!("td-gpu diagnostic requires Linux x86-64");

const SYS_MMAP: usize = 9;
const SYS_MUNMAP: usize = 11;
const SYS_IOCTL: usize = 16;
const SYS_PWRITE64: usize = 18;
const SYS_PRCTL: usize = 157;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(super) enum Request {
    Version = 0xc040_6400,
    Close = 0x4008_6409,
    Export = 0xc00c_642d,
    Import = 0xc00c_642e,
    Create = 0xc020_6440,
    Offset = 0xc008_6441,
    Context = 0xc010_6442,
    Submit = 0xc018_6444,
    Info = 0x4020_6445,
    Va = 0x4040_6448,
    Wait = 0xc020_6449,
}

#[allow(unsafe_code)]
fn syscall(n: usize, args: [usize; 6]) -> isize {
    let [a, b, c, d, e, f] = args;
    let result: isize;
    // SAFETY: Linux x86-64 ABI. Typed callers keep all operands alive,
    // including nested CS pointers. The instruction can modify memory.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") n as isize => result,
            in("rdi") a, in("rsi") b, in("rdx") c,
            in("r10") d, in("r8") e, in("r9") f,
            lateout("rcx") _, lateout("r11") _,
            options(nostack, preserves_flags),
        );
    }
    result
}

pub(super) fn watch_supervisor() -> Result<()> {
    use std::io::Write;
    // PR_SET_PDEATHSIG, SIGKILL. Catch a parent that already exited
    // by writing to the supervisor's private pipe after arming.
    if syscall(SYS_PRCTL, [1, 9, 0, 0, 0, 0]) != 0 {
        return Err(Error::Unsupported);
    }
    let mut pipe = std::io::stdout().lock();
    pipe.write_all(b"1\n")
        .and_then(|()| pipe.flush())
        .map_err(|_| Error::Unsupported)
}

fn ioctl<const N: usize>(card: BorrowedFd<'_>, op: Request, input: [u64; N]) -> Result<u64> {
    let size = (op as usize >> 16) & 0x3fff;
    if size != size_of_val(&input) {
        return Err(Error::Encoding);
    }
    let mut words;
    // Retry an interrupted query once. Never replay a mutation.
    let mut retry = matches!(op, Request::Wait | Request::Version | Request::Info)
        || (op == Request::Context && input.first() == Some(&4));
    loop {
        words = input;
        let rc = syscall(
            SYS_IOCTL,
            [
                card.as_raw_fd() as usize,
                op as usize,
                words.as_mut_ptr() as usize,
                0,
                0,
                0,
            ],
        );
        if rc == -4 && retry {
            retry = false;
            continue;
        }
        if rc != 0 {
            return Err(Error::System(op, (rc as i32).saturating_neg()));
        }
        break;
    }
    if op == Request::Version && words.get(2) != Some(&6) {
        return Err(Error::Unsupported);
    }
    words.first().copied().ok_or(Error::Encoding)
}

fn pair(low: u32, high: u32) -> u64 {
    u64::from(low) | (u64::from(high) << 32)
}
const COMPUTE: u32 = 1;

fn identify(info: [u32; 10]) -> Result<Chip> {
    let [_, _, _, _, align, length, rings, ip, _, _] = info;
    if rings & 1 == 0
        || align == 0
        || length == 0
        || !SLOT.is_multiple_of(u64::from(align))
        || !SLOT.is_multiple_of(u64::from(length))
    {
        return Err(Error::Unsupported);
    }
    Chip::from_gc(ip >> 16, (ip >> 8) & 255, ip & 255).ok_or(Error::Unsupported)
}

pub(super) fn probe(card: BorrowedFd<'_>) -> Result<Chip> {
    let meta = std::fs::metadata("/proc/self/fd/0").map_err(|_| Error::Unsupported)?;
    if card.as_raw_fd() != 0
        || !meta.file_type().is_char_device()
        || meta.rdev() >> 8 != 226
        || meta.rdev() & 255 >= 64
    {
        return Err(Error::Unsupported);
    }
    identify_driver(card)
}

fn identify_driver(card: BorrowedFd<'_>) -> Result<Chip> {
    let mut name = [0u8; 16];
    ioctl(
        card,
        Request::Version,
        [
            0,
            0,
            name.len() as u64,
            name.as_mut_ptr() as u64,
            0,
            0,
            0,
            0,
        ],
    )?;
    if !name.starts_with(b"amdgpu") {
        return Err(Error::Unsupported);
    }
    let mut info = [0u32; 10];
    ioctl(
        card,
        Request::Info,
        [info.as_mut_ptr() as u64, pair(40, 2), u64::from(COMPUTE), 0],
    )?;
    identify(info)
}

const BYTES: usize = size_of::<Image>() + 4 * desktop::WORDS;
pub(super) const LENGTHS: &[u64] = &[
    PAGE,
    PAGE,
    PAGE,
    PAGE,
    desktop::INPUT_WORDS as u64 * 4,
    desktop::OUTPUT_WORDS as u64 * 4,
];
// Both the shader cores and the command processor perform execute fetches.
pub(super) const ACCESS: &[u32] = &[2 | 8, 2 | 8, 2, 2 | 4, 2, 2 | 4];
const _: () = assert!(LENGTHS.len() == ACCESS.len() && BYTES == 13_225_984);

pub(super) fn ib_descriptor(pass: Pass) -> [u64; 4] {
    descriptor(IB + pass.offset(), pass.bytes() as u32)
}

fn descriptor(ib: u64, bytes: u32) -> [u64; 4] {
    // EMIT_MEM_SYNC requests the kernel acquire before the IB.
    [pair(0, 1 << 6), ib, pair(bytes, COMPUTE), 0]
}

struct Buffer {
    handle: u32,
    offset: usize,
    bytes: usize,
}

impl Buffer {
    fn create(card: BorrowedFd<'_>, bytes: usize) -> Result<Self> {
        if bytes == 0 || bytes > Layout::MAX_BYTES as usize || !bytes.is_multiple_of(PAGE as usize)
        {
            return Err(Error::Mapping);
        }
        let handle = ioctl(card, Request::Create, [bytes as u64, PAGE, 2, 1])? as u32;
        let offset = ioctl(card, Request::Offset, [u64::from(handle)])? as usize;
        if offset == 0 || !offset.is_multiple_of(PAGE as usize) {
            return Err(Error::Mapping);
        }
        Ok(Self {
            handle,
            offset,
            bytes,
        })
    }

    fn bind(
        &self,
        card: BorrowedFd<'_>,
        address: u64,
        offset: u64,
        length: u64,
        flags: u32,
    ) -> Result<()> {
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.bytes as u64)
        {
            return Err(Error::Mapping);
        }
        bind_handle(card, self.handle, address, offset, length, flags)
    }

    fn close(self, card: BorrowedFd<'_>) -> Result<()> {
        close_handle(card, self.handle)
    }

    fn upload(&self, card: BorrowedFd<'_>, mut words: impl Iterator<Item = u32>) -> Result<()> {
        self.transfer(card, Transfer::Upload(&mut words))
    }

    fn verify(&self, card: BorrowedFd<'_>, mut expected: impl Iterator<Item = u32>) -> Result<()> {
        self.transfer(
            card,
            Transfer::Read(&mut |word, actual| {
                compare(word, expected.next().ok_or(Error::Encoding)?, actual)
            }),
        )
    }

    fn map(&self, card: BorrowedFd<'_>, prot: usize) -> Result<usize> {
        let address = syscall(
            SYS_MMAP,
            [
                0,
                self.bytes,
                prot,
                1,
                card.as_raw_fd() as usize,
                self.offset,
            ],
        );
        if address <= 0 {
            return Err(Error::Mapping);
        }
        Ok(address as usize)
    }

    fn unmap(&self, address: usize) -> Result<()> {
        if syscall(SYS_MUNMAP, [address, self.bytes, 0, 0, 0, 0]) != 0 {
            return Err(Error::Mapping);
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    fn transfer(&self, card: BorrowedFd<'_>, transfer: Transfer<'_>) -> Result<()> {
        let prot = match transfer {
            Transfer::Upload(_) | Transfer::Patch(..) => 3,
            Transfer::Read(_) => 1,
        };
        let address = self.map(card, prot)?;
        let data = address as *mut u32;
        let count = self.bytes / 4;
        // SAFETY: the whole object is mapped, page aligned, with the
        // requested protections. Bound every write by the mapped word
        // count, including sparse writes. The read loop uses that count.
        // The GPU is idle and no reference is formed into the mapping.
        let result = unsafe {
            let write = |i, word| {
                if i >= count {
                    return Err(Error::Encoding);
                }
                data.wrapping_add(i).write_volatile(word);
                Ok(())
            };
            match transfer {
                Transfer::Upload(words) => (0..count).try_for_each(|i| {
                    let word = words.next().ok_or(Error::Encoding)?;
                    write(i, word)
                }),
                Transfer::Patch(grid, old) => {
                    changed_words(grid, old).try_for_each(|(i, word)| write(i, word))
                }
                Transfer::Read(check) => (0..count).try_for_each(|i| {
                    let actual = data.wrapping_add(i).read_volatile();
                    check(i, actual)
                }),
            }
        };
        self.unmap(address)?;
        result
    }
}

fn bind_handle(
    card: BorrowedFd<'_>,
    handle: u32,
    address: u64,
    offset: u64,
    length: u64,
    flags: u32,
) -> Result<()> {
    let op = if flags == 0 {
        pair(2, 0)
    } else {
        pair(1, flags)
    };
    ioctl(
        card,
        Request::Va,
        [u64::from(handle), op, address, offset, length, 0, 0, 0],
    )?;
    Ok(())
}

fn close_handle(card: BorrowedFd<'_>, handle: u32) -> Result<()> {
    ioctl(card, Request::Close, [u64::from(handle)])?;
    Ok(())
}

enum Transfer<'a> {
    Upload(&'a mut dyn Iterator<Item = u32>),
    Patch(&'a [u8], &'a [u8]),
    Read(&'a mut dyn FnMut(usize, u32) -> Result<()>),
}

fn compare(word: usize, expected: u32, actual: u32) -> Result<()> {
    if expected != actual {
        return Err(Error::Mismatch {
            word,
            expected,
            actual,
        });
    }
    Ok(())
}

struct Queue<F> {
    card: F,
    ctx: u32,
}

impl<F: AsFd> Queue<F> {
    fn create(card: F) -> Result<Self> {
        let ctx = ioctl(card.as_fd(), Request::Context, [1, 0])? as u32;
        Ok(Self { card, ctx })
    }

    fn state(&self) -> Result<()> {
        let flags = ioctl(
            self.card.as_fd(),
            Request::Context,
            [4, u64::from(self.ctx)],
        )?;
        if flags != 0 {
            return Err(Error::Reset(flags));
        }
        Ok(())
    }

    fn dispatch(&self, entries: &[u64], ib: [u64; 4]) -> Result<u64> {
        if !matches!(entries.len(), 1 | 3) {
            return Err(Error::Encoding);
        }
        let list = [0, pair(entries.len() as u32, 8), entries.as_ptr() as u64];
        let handles = [pair(6, 6), list.as_ptr() as u64];
        let commands = [pair(1, 8), ib.as_ptr() as u64];
        let chunks = [handles.as_ptr() as u64, commands.as_ptr() as u64];
        let seq = ioctl(
            self.card.as_fd(),
            Request::Submit,
            [u64::from(self.ctx), 2, chunks.as_ptr() as u64],
        )?;
        if matches!(seq, 0 | u64::MAX) {
            return Err(Error::Fence);
        }
        Ok(seq)
    }

    fn done(&self, seq: u64) -> Result<bool> {
        match ioctl(
            self.card.as_fd(),
            Request::Wait,
            [seq, 0, u64::from(COMPUTE), pair(0, self.ctx)],
        )? {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(Error::Fence),
        }
    }

    fn submit_image(
        &self,
        handles: [u32; 3],
        ib: [u64; 4],
        budget: Duration,
        on_dispatch: impl FnOnce(),
    ) -> Result<(u64, Duration)> {
        let entries = handles.map(u64::from);
        super::timed(
            budget,
            || self.state(),
            || {
                on_dispatch();
                self.dispatch(&entries, ib)
            },
            |seq| self.done(seq),
        )
    }

    fn release(self) -> Result<()> {
        ioctl(
            self.card.as_fd(),
            Request::Context,
            [2, u64::from(self.ctx)],
        )?;
        Ok(())
    }
}

pub(super) struct Compute<'a> {
    queue: Queue<BorrowedFd<'a>>,
    buffer: Buffer,
}

impl<'a> Compute<'a> {
    pub(super) fn create(card: BorrowedFd<'a>) -> Result<Self> {
        let queue = Queue::create(card)?;
        let buffer = Buffer::create(card, BYTES)?;
        let device = Self { queue, buffer };
        device.bind(true)?;
        Ok(device)
    }

    fn bind(&self, map: bool) -> Result<()> {
        let mut offset = 0;
        for (&flags, &length) in ACCESS.iter().zip(LENGTHS) {
            self.buffer.bind(
                self.queue.card,
                BASE + offset,
                offset,
                length,
                if map { flags } else { 0 },
            )?;
            offset += length;
        }
        Ok(())
    }
}

impl Device for Compute<'_> {
    fn state(&self) -> Result<()> {
        self.queue.state()
    }

    fn upload(&self, image: &Image) -> Result<()> {
        self.buffer.upload(
            self.queue.card,
            image
                .as_flattened()
                .iter()
                .copied()
                .chain((0..desktop::WORDS).map(desktop::initial)),
        )
    }
    fn read(&self, image: &mut Image, pass: Pass) -> Result<()> {
        let head = image.as_flattened_mut();
        self.buffer.transfer(
            self.queue.card,
            Transfer::Read(&mut |i, actual| {
                if let Some(word) = head.get_mut(i) {
                    *word = actual;
                    Ok(())
                } else {
                    compare(i, desktop::expected(i - head.len(), pass), actual)
                }
            }),
        )
    }

    fn submit(&self, pass: Pass) -> Result<u64> {
        self.queue
            .dispatch(&[u64::from(self.buffer.handle)], ib_descriptor(pass))
    }

    fn done(&self, seq: u64) -> Result<bool> {
        self.queue.done(seq)
    }

    fn release(self) -> Result<()> {
        self.bind(false)?;
        self.buffer.close(self.queue.card)?;
        self.queue.release()
    }
}

fn prime(card: BorrowedFd<'_>, op: Request, mut words: [u32; 3]) -> Result<[u32; 3]> {
    if !matches!(op, Request::Export | Request::Import) {
        return Err(Error::Encoding);
    }
    let rc = syscall(
        SYS_IOCTL,
        [
            card.as_raw_fd() as usize,
            op as usize,
            words.as_mut_ptr() as usize,
            0,
            0,
            0,
        ],
    );
    if rc != 0 {
        return Err(Error::System(op, (rc as i32).saturating_neg()));
    }
    Ok(words)
}

// The only handle exported is the completed, dedicated image.
#[allow(unsafe_code)]
fn export_image(card: BorrowedFd<'_>, output: &Buffer) -> Result<File> {
    let [_, _, raw] = prime(card, Request::Export, [output.handle, 0x80000, u32::MAX])?; // DRM_CLOEXEC
    let fd = i32::try_from(raw).map_err(|_| Error::Mapping)?;
    // SAFETY: PRIME_HANDLE_TO_FD installed a fresh fd in this process.
    // This is its only adoption, including when the size check fails.
    let file = unsafe { File::from_raw_fd(fd) };
    if file.metadata().map_err(|_| Error::Mapping)?.len() != output.bytes as u64 {
        return Err(Error::Mapping);
    }
    Ok(file)
}

fn client_chip(file: &File, minor: u8) -> Result<Chip> {
    let meta = file.metadata().map_err(|_| Error::Unsupported)?;
    if !meta.file_type().is_char_device()
        || !(128..192).contains(&minor)
        || meta.rdev() != (226 << 8) | u64::from(minor)
    {
        return Err(Error::Unsupported);
    }
    identify_driver(file.as_fd())
}

/// One private render file. Open one per independently reusable surface.
pub struct RenderNode {
    file: File,
    minor: u8,
    chip: Chip,
}

fn open_node(path: &str) -> Result<RenderNode> {
    use std::os::unix::fs::OpenOptionsExt;
    let minor = render::minor(path).ok_or(Error::Unsupported)?;
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(0x20000) // O_NOFOLLOW
        .open(path)
        .map_err(|error| Error::OpenRenderNode(error.kind()))?;
    let chip = client_chip(&file, minor)?;
    Ok(RenderNode { file, minor, chip })
}

const FRAME_WAIT: Duration = Duration::from_millis(16);

pub(crate) fn render_path(minor: u8) -> Option<[u8; 19]> {
    if !(128..192).contains(&minor) {
        return None;
    }
    let mut path = *b"/dev/dri/renderD000";
    *path.last_chunk_mut::<3>()? = [b'1', b'0' + minor / 10 % 10, b'0' + minor % 10];
    Some(path)
}

impl RenderNode {
    /// Probe only canonical local DRM render nodes, independent of feedback.
    pub fn discover() -> Option<Self> {
        (128..192).find_map(Self::open_minor)
    }

    fn open_minor(minor: u8) -> Option<Self> {
        Self::open(std::str::from_utf8(&render_path(minor)?).ok()?)
    }

    /// Open a fresh file for an image of the previously selected device.
    pub fn reopen(device: u64) -> Option<Self> {
        Self::open_minor(u8::try_from(device.checked_sub(226 << 8)?).ok()?)
    }

    /// Use the caller's permissions. Only qualified chips may present.
    pub fn open(path: &str) -> Option<Self> {
        let node = open_node(path).ok()?;
        (node.chip == Chip::Gfx1103).then_some(node)
    }

    /// Checked Linux dev_t for matching Wayland format feedback.
    pub fn device(&self) -> u64 {
        (226 << 8) | u64::from(self.minor)
    }

    /// Draw and retire a complete grid or text frame before exporting the image.
    /// Fall back to software on any failure.
    pub fn render(self, layout: Layout, grid: &[u8]) -> Option<Surface> {
        let client = Client::create(self.file, self.chip, layout, FRAME_WAIT).ok()?;
        client.draw(grid, None, None).ok()?;
        client.export().ok()
    }
}

/// Completed linear XRGB8888 image and its private rendering resources.
pub struct Surface {
    client: Client,
    image: File,
}

impl Surface {
    pub fn image(&self) -> &File {
        &self.image
    }

    pub fn layout(&self) -> Layout {
        self.client.layout
    }

    /// The caller must wait for compositor release before redrawing.
    /// Failure retires this surface permanently, including its DRM file.
    /// Pass a pixel band only when the rest of this image, including
    /// the margins, already matches the supplied complete grid.
    /// Supply the exact last input of this image to reuse unchanged
    /// blocks. Without it, replace the entire private input.
    pub fn redraw(
        self,
        grid: &[u8],
        pixels: Option<Range<usize>>,
        previous: Option<&[u8]>,
    ) -> Option<Self> {
        self.try_redraw(grid, pixels, previous).ok()
    }

    fn try_redraw(
        self,
        grid: &[u8],
        pixels: Option<Range<usize>>,
        previous: Option<&[u8]>,
    ) -> Result<Self> {
        self.client.draw(grid, pixels, previous)?;
        Ok(self)
    }
}

pub(super) fn client_image(
    path: &str,
    grid: &mut render::Grid,
    samples: &mut [Duration; super::SAMPLES],
    redraws: &mut [Duration; super::SAMPLES],
    copies: &mut [Duration; super::SAMPLES],
) -> Result<(Chip, File)> {
    let RenderNode { file, chip, .. } = open_node(path)?;
    let client = Client::create(file, chip, render::layout()?, Duration::from_secs(1))?;
    let ib = client.upload(grid, None, None)?;
    render::measure(samples, || client.submit(ib), || client.verify(grid, false))?;
    render::repaint(
        grid,
        redraws,
        |data| client.draw(data, None, None),
        |data, inverted| client.verify(data, inverted),
    )?;
    // No Wayland peer holds the export. Exercise reuse with the same
    // live PRIME descriptor and leave the original image in place.
    let mut surface = client.export()?;
    let reader = Reader::create(open_node(path)?, &surface)?;
    reader.copy()?;
    reader.verify(false)?;
    let mut inverted = *grid;
    render::invert(&mut inverted);
    surface = surface.try_redraw(&inverted, None, Some(grid))?;
    surface.client.verify(&inverted, true)?;
    reader.copy()?;
    reader.verify(true)?;
    surface = surface.try_redraw(grid, None, Some(&inverted))?;
    surface.client.verify(grid, false)?;
    let Surface { client, image } = surface;
    client.release()?;
    // The consumer must see the restored pixels even after producer teardown.
    render::measure(copies, || reader.copy(), || reader.verify(false))?;
    reader.release()?;
    Ok((chip, image))
}

// A fresh file imports one private export once. The imported handle has
// no CPU mapping offset and can never be a Buffer::transfer destination.
struct Reader {
    queue: Queue<File>,
    plan: render::ImportPlan,
    code: Buffer,
    source: u32,
    output: Buffer,
}

impl Reader {
    fn create(node: RenderNode, surface: &Surface) -> Result<Self> {
        let producer = surface
            .client
            .queue
            .card
            .metadata()
            .map_err(|_| Error::Unsupported)?;
        if node.chip != surface.client.chip || node.device() != producer.rdev() {
            return Err(Error::Unsupported);
        }
        let plan = render::ImportPlan::new(node.chip)?;
        let shape = |t: td_gpu::Target| (t.width, t.height, t.pitch, t.bytes);
        if shape(surface.layout().output()) != shape(plan.source) {
            return Err(Error::Mapping);
        }
        let queue = Queue::create(node.file)?;
        let card = queue.card.as_fd();
        let source = import_plane(card, surface.image.as_fd(), &plan)?;
        let code = Buffer::create(card, PAGE as usize)?;
        code.bind(card, Layout::EXECUTABLE, 0, PAGE, 2 | 8)?;
        code.upload(card, plan.code.iter().copied())?;
        let target = plan.destination;
        let output = Buffer::create(card, target.bytes as usize)?;
        output.bind(card, target.base, 0, target.bytes, 2 | 4)?;
        output.upload(card, std::iter::repeat(super::CANARY))?;
        Ok(Self {
            queue,
            plan,
            code,
            source,
            output,
        })
    }

    fn copy(&self) -> Result<(u64, Duration)> {
        self.queue.submit_image(
            [self.code.handle, self.source, self.output.handle],
            descriptor(render::ImportPlan::IB, SLOT as u32),
            Duration::from_secs(1),
            || {},
        )
    }

    fn verify(&self, inverted: bool) -> Result<()> {
        let card = self.queue.card.as_fd();
        self.code.verify(card, self.plan.code.iter().copied())?;
        self.output.verify(
            card,
            (0..self.output.bytes / 4).map(|i| self.plan.expected(i, inverted)),
        )?;
        self.queue.state()
    }

    fn release(self) -> Result<()> {
        let card = self.queue.card.as_fd();
        retire_plane(card, self.source, &self.plan)?;
        for (buffer, base) in [
            (self.code, Layout::EXECUTABLE),
            (self.output, self.plan.destination.base),
        ] {
            buffer.bind(card, base, 0, buffer.bytes as u64, 0)?;
            buffer.close(card)?;
        }
        self.queue.release()
    }
}

fn import_plane(
    card: BorrowedFd<'_>,
    image: BorrowedFd<'_>,
    plan: &render::ImportPlan,
) -> Result<u32> {
    let [source, _, _] = prime(card, Request::Import, [0, 0, image.as_raw_fd() as u32])?;
    bind_handle(card, source, plan.source.base, 0, plan.source.bytes, 2)?;
    Ok(source)
}

fn retire_plane(card: BorrowedFd<'_>, source: u32, plan: &render::ImportPlan) -> Result<()> {
    let input = plan.source;
    bind_handle(card, source, input.base, 0, input.bytes, 0)?;
    close_handle(card, source)
}

/// Operations permitted on the worker's private render file after setup.
pub const SNAPSHOT_IOCTLS: &[u32] = &[
    Request::Close as u32,
    Request::Import as u32,
    Request::Create as u32,
    Request::Offset as u32,
    Request::Context as u32,
    Request::Submit as u32,
    Request::Va as u32,
    Request::Wait as u32,
];

/// One linear XRGB8888 or ARGB8888 plane. Measure the dma-buf before use.
pub struct LinearPlane {
    pub width: u16,
    pub height: u16,
    pub pitch: u32,
    pub offset: u32,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotError {
    /// No submission, or the read has already retired.
    Retry,
    /// The producer must not reuse this image.
    Unretired,
}

/// One helper's render file. Never share a context or GPU objects with
/// display submission. Only the private result is mapped for CPU reads.
pub struct Snapshotter {
    queue: Queue<File>,
    chip: Chip,
    code: Buffer,
    output: Option<SnapshotOutput>,
}

struct SnapshotOutput {
    base: u64,
    buffer: Buffer,
    address: usize,
}

impl SnapshotOutput {
    fn unmap(&mut self) -> Result<()> {
        if self.address != 0 {
            self.buffer.unmap(std::mem::take(&mut self.address))?;
        }
        Ok(())
    }
}

impl Drop for SnapshotOutput {
    fn drop(&mut self) {
        let _ = self.unmap();
    }
}

impl Snapshotter {
    /// Open and probe before confinement, before receiving any client fd.
    pub fn open(path: &str) -> Option<Self> {
        let node = RenderNode::open(path)?;
        let queue = Queue::create(node.file).ok()?;
        let card = queue.card.as_fd();
        let code = Buffer::create(card, PAGE as usize).ok()?;
        code.bind(card, Layout::EXECUTABLE, 0, PAGE, 2 | 8).ok()?;
        Some(Self {
            queue,
            chip: node.chip,
            code,
            output: None,
        })
    }

    /// For the helper's seccomp filter.
    pub fn render_fd(&self) -> u32 {
        self.queue.card.as_raw_fd() as u32
    }

    /// Only call from a disposable helper, after the producer fence.
    /// On failure abandon this file and discard all destination writes.
    pub fn copy(
        mut self,
        image: BorrowedFd<'_>,
        plane: LinearPlane,
        destination: BorrowedFd<'_>,
    ) -> std::result::Result<Self, SnapshotError> {
        let mut failure = SnapshotError::Retry;
        self.snapshot(image, plane, destination, &mut failure)
            .map_err(|_| failure)?;
        Ok(self)
    }

    /// Fill only the damage in an idle, compositor-owned PRIME export.
    /// Never use the producer's plane as the writable destination.
    pub fn copy_into(
        mut self,
        image: BorrowedFd<'_>,
        plane: LinearPlane,
        destination: BorrowedFd<'_>,
        placement: super::Placement,
    ) -> std::result::Result<Self, SnapshotError> {
        let mut failure = SnapshotError::Retry;
        let submit = || -> Result<()> {
            let plan = render::ImportPlan::placed(self.chip, plane, placement)?;
            let target = plan.destination;
            // The packed fallback may retain a binding at target.base.
            self.release_output()?;
            let card = self.queue.card.as_fd();
            self.code.upload(card, plan.code.iter().copied())?;
            let source = import_plane(card, image, &plan)?;
            let [out, _, _] = prime(
                card,
                Request::Import,
                [0, 0, destination.as_raw_fd() as u32],
            )?;
            if out == source || out == self.code.handle {
                return Err(Error::Mapping);
            }
            bind_handle(card, out, target.base, 0, target.bytes, 2 | 4)?;
            self.queue.submit_image(
                [self.code.handle, source, out],
                descriptor(render::ImportPlan::IB, SLOT as u32),
                Duration::from_millis(750),
                || failure = SnapshotError::Unretired,
            )?;
            failure = SnapshotError::Retry;
            bind_handle(card, out, target.base, 0, target.bytes, 0)?;
            close_handle(card, out)?;
            retire_plane(card, source, &plan)?;
            self.queue.state()
        };
        submit().map_err(|_| failure)?;
        Ok(self)
    }

    fn release_output(&mut self) -> Result<()> {
        let card = self.queue.card.as_fd();
        if let Some(mut old) = self.output.take() {
            old.unmap()?;
            old.buffer
                .bind(card, old.base, 0, old.buffer.bytes as u64, 0)?;
            close_handle(card, old.buffer.handle)?;
        }
        Ok(())
    }

    fn snapshot(
        &mut self,
        image: BorrowedFd<'_>,
        plane: LinearPlane,
        destination: BorrowedFd<'_>,
        failure: &mut SnapshotError,
    ) -> Result<()> {
        let plan = render::ImportPlan::linear(
            self.chip,
            plane.width,
            plane.height,
            plane.pitch,
            plane.bytes,
            plane.offset,
            u32::from(plane.width) * 4,
        )?;
        let target = plan.destination;
        if !self
            .output
            .as_ref()
            .is_some_and(|out| out.base == target.base && out.buffer.bytes as u64 == target.bytes)
        {
            self.release_output()?;
            let card = self.queue.card.as_fd();
            let output = Buffer::create(card, target.bytes as usize)?;
            output.bind(card, target.base, 0, target.bytes, 2 | 4)?;
            self.output = Some(SnapshotOutput {
                base: target.base,
                address: output.map(card, 1)?,
                buffer: output,
            });
        }
        let output = self.output.as_ref().ok_or(Error::Mapping)?;
        let card = self.queue.card.as_fd();
        self.code.upload(card, plan.code.iter().copied())?;
        let source = import_plane(card, image, &plan)?;
        self.queue.submit_image(
            [self.code.handle, source, output.buffer.handle],
            descriptor(render::ImportPlan::IB, SLOT as u32),
            Duration::from_millis(750),
            || *failure = SnapshotError::Unretired,
        )?;
        *failure = SnapshotError::Retry;
        retire_plane(card, source, &plan)?;
        // Only visible words, after the fence. Never borrow GEM memory.
        let bytes = usize::from(plane.width) * 4 * usize::from(plane.height);
        if bytes > output.buffer.bytes
            || syscall(
                SYS_PWRITE64,
                [
                    destination.as_raw_fd() as usize,
                    output.address,
                    bytes,
                    0,
                    0,
                    0,
                ],
            ) != bytes as isize
        {
            return Err(Error::Mapping);
        }
        self.queue.state()
    }
}

struct Client {
    budget: Duration,
    layout: Layout,
    chip: Chip,
    queue: Queue<File>,
    code: Buffer,
    input: Buffer,
    output: Buffer,
}

pub(super) fn input_words(grid: &[u8]) -> impl Iterator<Item = u32> + '_ {
    grid.as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes)
        .chain(std::iter::repeat(0))
}

// A block holds one terminal glyph mask. Compare ordinary CPU slices,
// never the write-combined mapping.
pub(super) fn changed_words<'a>(
    grid: &'a [u8],
    old: &'a [u8],
) -> impl Iterator<Item = (usize, u32)> + 'a {
    const BLOCK: usize = 1024;
    grid.chunks(BLOCK)
        .enumerate()
        .filter_map(move |(index, bytes)| {
            let start = index * BLOCK;
            (old.get(start..start + bytes.len()) != Some(bytes)).then_some((start / 4, bytes))
        })
        .flat_map(|(first, bytes)| {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .map(move |(i, word)| (first + i, u32::from_le_bytes(*word)))
        })
}

impl Client {
    fn create(file: File, chip: Chip, layout: Layout, budget: Duration) -> Result<Self> {
        let queue = Queue::create(file)?;
        let card = queue.card.as_fd();
        let code = Buffer::create(card, Layout::PAGE as usize)?;
        let input = Buffer::create(card, layout.input_bytes() as usize)?;
        let output = Buffer::create(card, layout.output().bytes as usize)?;
        code.bind(card, Layout::EXECUTABLE, 0, Layout::PAGE, 2 | 8)?;
        input.bind(card, Layout::INPUT, 0, input.bytes as u64, 2)?;
        output.bind(card, layout.output().base, 0, output.bytes as u64, 2 | 4)?;
        output.upload(card, std::iter::repeat(0))?;
        Ok(Self {
            budget,
            layout,
            chip,
            queue,
            code,
            input,
            output,
        })
    }

    fn encode<'b>(&self, grid: &[u8], words: &'b mut [u32; WORDS]) -> Result<Submission<'b>> {
        self.layout
            .encode(self.chip, grid, words)
            .map_err(|_| Error::Encoding)
    }

    fn upload(
        &self,
        grid: &[u8],
        pixels: Option<Range<usize>>,
        previous: Option<&[u8]>,
    ) -> Result<[u64; 4]> {
        let mut words = [0; WORDS];
        let frame = match pixels {
            Some(band) => self
                .layout
                .encode_rows(self.chip, grid, band, &mut words)
                .map_err(|_| Error::Encoding)?,
            None => self.encode(grid, &mut words)?,
        };
        self.code.upload(
            self.queue.card.as_fd(),
            frame.upload.iter().copied().chain(std::iter::repeat(0)),
        )?;
        let card = self.queue.card.as_fd();
        if let Some(old) = previous.filter(|old| old.len() == grid.len()) {
            self.input.transfer(card, Transfer::Patch(grid, old))?;
        } else {
            self.input.upload(card, input_words(grid))?;
        }
        Ok(descriptor(frame.ib, frame.ib_bytes))
    }

    fn draw(
        &self,
        grid: &[u8],
        pixels: Option<Range<usize>>,
        previous: Option<&[u8]>,
    ) -> Result<Duration> {
        let start = Instant::now();
        let ib = self.upload(grid, pixels, previous)?;
        self.submit(ib)?;
        Ok(start.elapsed())
    }

    fn submit(&self, ib: [u64; 4]) -> Result<(u64, Duration)> {
        self.queue.submit_image(
            [self.code.handle, self.input.handle, self.output.handle],
            ib,
            self.budget,
            || {},
        )
    }

    fn verify(&self, grid: &[u8], inverted: bool) -> Result<()> {
        let mut words = [0; WORDS];
        let frame = self.encode(grid, &mut words)?;
        self.code.verify(
            self.queue.card.as_fd(),
            frame.upload.iter().copied().chain(std::iter::repeat(0)),
        )?;
        self.input
            .verify(self.queue.card.as_fd(), input_words(grid))?;
        self.output.verify(
            self.queue.card.as_fd(),
            (0..self.output.bytes / 4).map(|i| render::expected(i, inverted)),
        )?;
        self.queue.state()
    }

    fn export(self) -> Result<Surface> {
        let image = export_image(self.queue.card.as_fd(), &self.output)?;
        Ok(Surface {
            client: self,
            image,
        })
    }

    fn release(self) -> Result<()> {
        for (buffer, va) in [
            (self.code, Layout::EXECUTABLE),
            (self.input, Layout::INPUT),
            (self.output, self.layout.output().base),
        ] {
            buffer.bind(self.queue.card.as_fd(), va, 0, buffer.bytes as u64, 0)?;
            buffer.close(self.queue.card.as_fd())?;
        }
        self.queue.release()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_client_ioctls_on_other_files() -> std::io::Result<()> {
        let null = File::open("/dev/null")?;
        assert_eq!(client_chip(&null, 128), Err(Error::Unsupported));
        assert_eq!(
            descriptor(BASE + 512, 768),
            [1 << 38, BASE + 512, (1 << 32) | 768, 0]
        );
        for bytes in [0, 1, 4095, 4097, Layout::MAX_BYTES as usize + 4096] {
            assert!(matches!(
                Buffer::create(null.as_fd(), bytes),
                Err(Error::Mapping)
            ));
        }
        Ok(())
    }
    #[test]
    fn only_supported_compute_ring_and_discovery_ip() {
        let mut info = [11, 0, 0, 0, 32, 32, 1, 0x0b0001, 0, 0];
        assert_eq!(identify(info), Ok(Chip::Gfx1103));
        let [_, _, _, _, _, _, _, ip, _, _] = &mut info;
        *ip = 0x0b0501;

        assert_eq!(identify(info), Ok(Chip::Gfx1151));
        for (start, len, rings, ip) in [
            (0, 32, 1, 0x0b0001),
            (32, 512, 1, 0x0b0001),
            (32, 32, 2, 0x0b0001),
            (32, 32, 1, 0x0b0003),
        ] {
            assert_eq!(
                identify([11, 0, 0, 0, start, len, rings, ip, 0, 0]),
                Err(Error::Unsupported)
            );
        }
    }
}
