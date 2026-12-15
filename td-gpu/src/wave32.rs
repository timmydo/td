//! Wave32 solid fill. The only sources besides registers are inline
//! unsigned shift counts. All register assignments are fixed here.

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
