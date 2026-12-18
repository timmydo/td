//! Wave32 kernels with fixed register assignments.

const fn vgpr(n: u32) -> u32 {
    256 + n
}

const fn shift_add(value: u32, shift: u32, addend: u32) -> [u32; 2] {
    // V_LSHL_ADD_U32 v0, value, shift, addend
    [0xd646_0000, value | ((128 + shift) << 9) | (addend << 18)]
}

const fn mul(dst: u32, left: u32, right: u32) -> u32 {
    0x9600_0000 | (dst << 16) | (right << 8) | left
}

const fn cmpx_gt(left: u32, right_vgpr: u32) -> u32 {
    0x7d98_0000 | (right_vgpr << 9) | left
}

const fn mov(dst_vgpr: u32, source: u32) -> u32 {
    0x7e00_0200 | (dst_vgpr << 17) | source
}

const fn store(offset_vgpr: u32, data_vgpr: u32, base_sgpr: u32) -> [u32; 2] {
    [
        0xdc6a_0000,
        offset_vgpr | (data_vgpr << 8) | (base_sgpr << 16),
    ]
}

const COLOR: u32 = 2;
const PITCH: u32 = 3;
const WIDTH: u32 = 4;
const GROUP_X: u32 = 5;
const ROW: u32 = 6;
const WAIT_STORES: u32 = 0xbc7c_0000;
const END: u32 = 0xbfb0_0000;

pub(super) const FILL: &[u32] = &{
    let [x, x_args] = shift_add(GROUP_X, 5, vgpr(0));
    let [offset, offset_args] = shift_add(vgpr(0), 2, ROW);
    let [write, write_args] = store(0, 1, 0);
    [
        mul(ROW, ROW, PITCH),
        x,
        x_args,
        // Disable lanes outside the right edge before the only store.
        cmpx_gt(WIDTH, 0),
        offset,
        offset_args,
        mov(1, COLOR),
        write,
        write_args,
        WAIT_STORES,
        END,
    ]
};

// Source and destination offsets share X, but each uses its own row pitch.
const WAIT_LOADS: u32 = 0xbf89_03f7;
const fn load(dst: u32, offset: u32, base: u32) -> [u32; 2] {
    [0xdc52_0000, (dst << 24) | (base << 16) | offset]
}

macro_rules! blit {
    ($($body:expr),+) => {blit!(@offset [] $($body),+)};
    (@offset [$($prefix:expr),*] $($body:expr),+) => {&{
        let [x, x_args] = shift_add(7,5,vgpr(0));
        let [offset, src] = shift_add(vgpr(0),2,8);
        let [_, dst] = shift_add(vgpr(0),2,9);
        let [read, input] = load(1,1,2);
        let [write, output] = store(0,4,0);
        [
            mul(9,8,4),mul(8,8,5),x,x_args,cmpx_gt(6,0),
            offset|1,src,offset,dst,$($prefix,)*read,input,
            $($body),+,
            write,output,WAIT_STORES,END,
        ]
    }};
}

pub(super) const COPY: &[u32] = blit!(WAIT_LOADS, 0x3608_02ff, 0x00ff_ffff);
pub(super) const SNAPSHOT: &[u32] = blit!(WAIT_LOADS, mov(4, vgpr(1)));

// The first 4096 words are 16 coverage ramps. A set high bit selects
// literal RGB. Both reads stay inside the allocation for any input word.
pub(super) const TEXT: &[u32] = &{
    let [shift, args] = shift_add(vgpr(2), 2, 128);
    let [read, ramp] = load(4, 2, 2);
    *blit!(@offset [0x4a02_02ff, 16384]
        WAIT_LOADS,
        0x3604_02ff, 4095, // v2 = input & 4095
        shift | 2, args,
        read, ramp, WAIT_LOADS,
        0x3206_029f, // v3 = input >> 31
        0x1602_0303, // v1 = low24(input) * v3
        0x4c06_0681, // v3 = 1 - v3
        0x1608_0903, // v4 = low24(ramp) * v3
        0x4a08_0901  // v4 += v1
    )
};

const fn extract_args(input: u32, shift: u32) -> u32 {
    vgpr(input) | ((128 + shift) << 9) | (136 << 18)
}

// v3 holds inverse alpha. Each channel appends to v4 from red to blue.
// The reciprocal gives exact floor(product/255) through 255*255.
macro_rules! over {
    ($($shift:expr),+) => {{
        let [read,dst]=load(2,0,0);
        blit!(read,dst,WAIT_LOADS,
            0x3206_0298, // v3 = src >> 24
            0x4c06_06ff, 255, // v3 = 255 - v3
            mov(4,128),
            $(
                0xd610_0005, extract_args(2,$shift),
                0x160a_0b03, // v5 *= v3
                0x160a_0aff, 0x8081, // v5 *= 32897
                0x320a_0a97, // v5 >>= 23
                0xd610_0006, extract_args(1,$shift),
                0x4a0a_0b06, // v5 += v6
                0x260a_0aff, 255, // v5 = min(v5,255)
                0xd646_0004, 0x0415_1104 // v4 = (v4 << 8) + v5
            ),+
        )
    }};
}

pub(super) const OVER: &[u32] = over!(16, 8, 0);

// s12:s14 identify the column, cell row and scanline in the mask.
pub(super) const GLYPH_GRID: &[u32] = &{
    let [add, cell] = shift_add(12, 0, vgpr(1));
    let [_, index] = shift_add(vgpr(1), 2, 128);
    let [_, pixel] = shift_add(18, 0, vgpr(0));
    let [_, band] = shift_add(vgpr(2), 2, 16);
    let [_, line] = shift_add(vgpr(2), 0, 17);
    let [_, mask] = shift_add(14, 5, vgpr(0));
    let [_, bits] = shift_add(vgpr(4), 3, 128);
    let [_, glyph] = shift_add(vgpr(5), 10, vgpr(3));
    let [_, color] = shift_add(vgpr(5), 2, 128);
    let [read, ids] = load(5, 1, 6);
    let [_, coverage] = load(5, 3, 2);
    let [_, table] = load(6, 5, 4);
    let [write, dst] = store(2, 6, 0);
    [
        mul(15, 13, 10),
        mul(16, 13, 11),
        mul(16, 16, 8),
        mul(17, 14, 8),
        mul(18, 12, 9),
        cmpx_gt(9, 0),
        // v1 is the cell offset, v2 the framebuffer offset.
        mov(1, 15),
        add | 1,
        cell,
        add | 1,
        index,
        add | 2,
        pixel,
        add | 2,
        band,
        add | 2,
        line,
        // Align the A8 load down and retain the byte shift in v4.
        add | 3,
        mask,
        0x3608_0083,
        add | 4,
        bits,
        0x3606_06c4,
        read,
        ids,
        WAIT_LOADS,
        0xd610_0005,
        extract_args(5, 0),
        add | 3,
        glyph,
        read,
        coverage,
        WAIT_LOADS,
        0xd610_0005,
        vgpr(5) | (vgpr(4) << 9) | (136 << 18),
        add | 5,
        color,
        read,
        table,
        WAIT_LOADS,
        0x360c_0cff,
        0x00ff_ffff,
        write,
        dst,
        WAIT_STORES,
        END,
    ]
};
