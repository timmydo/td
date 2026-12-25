//! Fixed-output source pins owned by the recipe catalog.
//!
//! This replaces the old external source lock directory. The keys are the
//! staged input names recipes declare through `source_input(...)` or `inputs`.

use crate::types::SourcePin;

struct PinDef {
    key: &'static str,
    aliases: &'static [&'static str],
    url: &'static str,
    sha256: &'static str,
    file: &'static str,
    /// The upstream release this pin is, as its watch spells versions
    /// (`source_watches.rs`).
    version: &'static str,
}

/// Each pin's key and upstream release, in table order.
pub fn versions() -> Vec<(&'static str, &'static str)> {
    PINS.iter().map(|pin| (pin.key, pin.version)).collect()
}

const PINS: &[PinDef] = &[
    PinDef {
        key: "ca-certificates-source",
        aliases: &[],
        // Mozilla's trust store as rendered in PEM form by curl. Pin the dated
        // extract rather than curl's moving cacert.pem URL so a reviewed update
        // changes both the source name and its published adjacent SHA-256.
        url: "https://curl.se/ca/cacert-2026-12-03.pem",
        sha256: "e356a5219f234da64b8589947e3a6f1ed9fc0906358c8d354d804bf3c0ff2f12",
        file: "cacert-2026-12-03.pem",
        version: "2026-12-03",
    },
    PinDef {
        key: "fd-source",
        aliases: &[],
        url: "https://static.crates.io/crates/fd-find/fd-find-10.5.2.crate",
        sha256: "f7e6acb754467c87dddb589ea068a0b07249da8b99231fec1c329419c9cfc72e",
        file: "fd-find-10.5.2.crate",
        version: "10.5.2",
    },
    PinDef {
        key: "git-x86-64-source",
        aliases: &[],
        // Git 2.98.0 is the source-built daily-driver client. Its td configuration
        // keeps local repositories and dispatches SSH remotes through the separate
        // td-ssh package and HTTP(S) remotes through td-net's helper, while
        // omitting language runtimes, libcurl, WebDAV, and direct OpenSSL use.
        url: "https://www.kernel.org/pub/software/scm/git/git-2.98.0.tar.xz",
        sha256: "e47d8a27b093a7f1c3bb7dd0b11af9a9f187b14b62349033f45e7e3c7ad15725",
        file: "git-2.98.0.tar.xz",
        version: "2.98.0",
    },
    PinDef {
        key: "jetbrains-mono-nerd-font-source",
        aliases: &[],
        // Pinned upstream data (TRUST.md): the Nerd Fonts release archive of
        // JetBrains Mono, compiled TrueType faces td-ui parses and never runs.
        url: "https://github.com/ryanoasis/nerd-fonts/releases/download/v3.5.1/JetBrainsMono.tar.xz",
        sha256: "04d5e8f903693f9dd13e16f867e994834e681eb3c72c0d337a770dcda09010cf",
        file: "jetbrains-mono-nerd-font-3.5.1.tar.xz",
        version: "3.5.1",
    },
    PinDef {
        key: "nerd-fonts-nerd-fonts-license-source",
        aliases: &[],
        // The notices the Nerd Fonts repository carries at the release's tag
        // for the face's own licence and each merged icon set that has one;
        // jetbrains-mono-nerd-font ships them beside the faces.
        url: "https://raw.githubusercontent.com/ryanoasis/nerd-fonts/v3.5.1/LICENSE",
        sha256: "1f6ad4edae6479aaace3112ede5279a23284ae54b2a34db66357aef5f64df160",
        file: "nerd-fonts-3.5.1-nerd-fonts-LICENSE",
        version: "3.5.1",
    },
    PinDef {
        key: "nerd-fonts-codicons-license-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/ryanoasis/nerd-fonts/v3.5.1/src/glyphs/codicons/LICENSE.txt",
        sha256: "d6239afa918961b465b07bf7411cbe34ff6685854f58553db7966f4881a0211f",
        file: "nerd-fonts-3.5.1-codicons-LICENSE.txt",
        version: "3.5.1",
    },
    PinDef {
        key: "nerd-fonts-font-awesome-license-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/ryanoasis/nerd-fonts/v3.5.1/src/glyphs/font-awesome/LICENSE.txt",
        sha256: "de784a808496d49f5f80dd9d1d6e9a51cff712cfbc339e7c25155631ae3cdb5d",
        file: "nerd-fonts-3.5.1-font-awesome-LICENSE.txt",
        version: "3.5.1",
    },
    PinDef {
        key: "nerd-fonts-materialdesign-license-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/ryanoasis/nerd-fonts/v3.5.1/src/glyphs/materialdesign/LICENSE",
        sha256: "3bae6305bcaa6d10219b999f65c342034c2d40b1c0e8567fa08605e73ccba829",
        file: "nerd-fonts-3.5.1-materialdesign-LICENSE",
        version: "3.5.1",
    },
    PinDef {
        key: "nerd-fonts-octicons-license-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/ryanoasis/nerd-fonts/v3.5.1/src/glyphs/octicons/LICENSE",
        sha256: "4f886642f9e8d99eeadd484acdac011c3fde8a338faf52f5ca1408c13b9a9b63",
        file: "nerd-fonts-3.5.1-octicons-LICENSE",
        version: "3.5.1",
    },
    PinDef {
        key: "nerd-fonts-pomicons-license-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/ryanoasis/nerd-fonts/v3.5.1/src/glyphs/pomicons/LICENSE",
        sha256: "cb4797a9745683f287c28833db596e9d68ec43082d59359b3a49c504f0f610ce",
        file: "nerd-fonts-3.5.1-pomicons-LICENSE",
        version: "3.5.1",
    },
    PinDef {
        key: "nerd-fonts-powerline-extra-license-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/ryanoasis/nerd-fonts/v3.5.1/src/glyphs/powerline-extra/LICENSE",
        sha256: "544307a58e6826c24145b2af1c3578b53e2e21ae0e6c67ab4c6abd544304d26a",
        file: "nerd-fonts-3.5.1-powerline-extra-LICENSE",
        version: "3.5.1",
    },
    PinDef {
        key: "nerd-fonts-powerline-symbols-license-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/ryanoasis/nerd-fonts/v3.5.1/src/glyphs/powerline-symbols/LICENSE.txt",
        sha256: "46d5355e4734468135d8e4a30d0916292cc4df2b3ec30aa68c866f82497933be",
        file: "nerd-fonts-3.5.1-powerline-symbols-LICENSE.txt",
        version: "3.5.1",
    },
    PinDef {
        key: "nerd-fonts-weather-icons-license-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/ryanoasis/nerd-fonts/v3.5.1/src/glyphs/weather-icons/OFL.txt",
        sha256: "69cdedc8a4f57a30d68e4f045af8b9cce0ec3b1a6e7eec1ad41737c894f26790",
        file: "nerd-fonts-3.5.1-weather-icons-OFL.txt",
        version: "3.5.1",
    },
    PinDef {
        key: "noto-sans-regular-source",
        aliases: &[],
        // Pinned upstream data (TRUST.md): Noto Sans and Noto Serif 2.015,
        // the static unhinted TrueType faces of Noto's distribution
        // repository at its commit, which td-ui parses and never runs;
        // noto-fonts copies them and builds nothing.
        url: "https://raw.githubusercontent.com/notofonts/notofonts.github.io/28b15b4b43b7bed62b5cf6e6b0b5ff5846270535/fonts/NotoSans/unhinted/ttf/NotoSans-Regular.ttf",
        sha256: "f3961a9cde016d41a4879aecda1474d3a36d6bf54fa0e4643de029cc2248b0e8",
        file: "noto-sans-2.015-Regular.ttf",
        version: "2.015",
    },
    PinDef {
        key: "noto-sans-bold-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/notofonts/notofonts.github.io/28b15b4b43b7bed62b5cf6e6b0b5ff5846270535/fonts/NotoSans/unhinted/ttf/NotoSans-Bold.ttf",
        sha256: "87cb2d84472a7d66da659ee47b6cdb9552326e8c128245231f191b6ac72529d9",
        file: "noto-sans-2.015-Bold.ttf",
        version: "2.015",
    },
    PinDef {
        key: "noto-sans-italic-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/notofonts/notofonts.github.io/28b15b4b43b7bed62b5cf6e6b0b5ff5846270535/fonts/NotoSans/unhinted/ttf/NotoSans-Italic.ttf",
        sha256: "678288f868807d4d64a6f3b51466871d117d915780381ce9d0ed4b3bcbd06d37",
        file: "noto-sans-2.015-Italic.ttf",
        version: "2.015",
    },
    PinDef {
        key: "noto-sans-bold-italic-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/notofonts/notofonts.github.io/28b15b4b43b7bed62b5cf6e6b0b5ff5846270535/fonts/NotoSans/unhinted/ttf/NotoSans-BoldItalic.ttf",
        sha256: "3d367743f371f28671d2764e911a53d7c20ec9b6aa8791d059e7090389fc52a5",
        file: "noto-sans-2.015-BoldItalic.ttf",
        version: "2.015",
    },
    PinDef {
        key: "noto-serif-regular-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/notofonts/notofonts.github.io/28b15b4b43b7bed62b5cf6e6b0b5ff5846270535/fonts/NotoSerif/unhinted/ttf/NotoSerif-Regular.ttf",
        sha256: "a15cfbbc1539d707115111d672d590a3d70d4f74b4c0a315956da20ae19a14e1",
        file: "noto-serif-2.015-Regular.ttf",
        version: "2.015",
    },
    PinDef {
        key: "noto-serif-bold-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/notofonts/notofonts.github.io/28b15b4b43b7bed62b5cf6e6b0b5ff5846270535/fonts/NotoSerif/unhinted/ttf/NotoSerif-Bold.ttf",
        sha256: "24ad531e6b05ddad8c3d89572d2c93eb86a6b74e652ce7ee3c3e171de68e84c3",
        file: "noto-serif-2.015-Bold.ttf",
        version: "2.015",
    },
    PinDef {
        key: "noto-serif-italic-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/notofonts/notofonts.github.io/28b15b4b43b7bed62b5cf6e6b0b5ff5846270535/fonts/NotoSerif/unhinted/ttf/NotoSerif-Italic.ttf",
        sha256: "c4b3c971741ecdb40f5a443bce754e8fe91efe761b6ea10c92be7c3597cdadc4",
        file: "noto-serif-2.015-Italic.ttf",
        version: "2.015",
    },
    PinDef {
        key: "noto-serif-bold-italic-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/notofonts/notofonts.github.io/28b15b4b43b7bed62b5cf6e6b0b5ff5846270535/fonts/NotoSerif/unhinted/ttf/NotoSerif-BoldItalic.ttf",
        sha256: "1bc4f86502eaa368718f6192bee022ea9a703d5af1c18b7d291212657b63074a",
        file: "noto-serif-2.015-BoldItalic.ttf",
        version: "2.015",
    },
    PinDef {
        key: "noto-fonts-license-source",
        aliases: &[],
        // The SIL Open Font License both families are under, from the source
        // repository at the release's tag; its text is the same at the
        // NotoSerif-v2.015 tag.
        url: "https://raw.githubusercontent.com/notofonts/latin-greek-cyrillic/NotoSans-v2.015/OFL.txt",
        sha256: "cee9892f9f0cc8fe882c9e9537ee6a89621d86ee7ceaf70b02e2b2b1c25c061a",
        file: "noto-fonts-2.015-OFL.txt",
        version: "2.015",
    },
    PinDef {
        key: "linux-firmware-amdgpu-dcn-3-5-1-dmcub-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/dcn_3_5_1_dmcub.bin",
        sha256: "98a93f51c21ea11c9f2046aa4b78bcbcaa1ea7adeb2d6bf4877c5e28230cfe44",
        file: "linux-firmware-20261124-amdgpu-dcn_3_5_1_dmcub.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-5-1-imu-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_5_1_imu.bin",
        sha256: "0aaca8a01b2237fca1b3c0cd082b5e12a271df334ff368bbf8e2be17f192b785",
        file: "linux-firmware-20261124-amdgpu-gc_11_5_1_imu.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-5-1-me-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_5_1_me.bin",
        sha256: "4c4dd30c22d4f7f2c5d3a19c645f505e30cdac115a91c65791e2651b22932175",
        file: "linux-firmware-20261124-amdgpu-gc_11_5_1_me.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-5-1-mec-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_5_1_mec.bin",
        sha256: "e49964d5e58686c53e66d98d4e3b9fab70e98fad3b28379c6e60aed03c83ee80",
        file: "linux-firmware-20261124-amdgpu-gc_11_5_1_mec.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-5-1-mes1-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_5_1_mes1.bin",
        sha256: "02edbd9fe20ff73977046c5159a92187447dd5e9cb11b0a7be6343e2df40db20",
        file: "linux-firmware-20261124-amdgpu-gc_11_5_1_mes1.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-5-1-mes-2-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_5_1_mes_2.bin",
        sha256: "588c11015b4bfdd81ff814c96d059552d204942f1beb772aeb5d46d006e35945",
        file: "linux-firmware-20261124-amdgpu-gc_11_5_1_mes_2.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-5-1-pfp-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_5_1_pfp.bin",
        sha256: "633404d8db1dc03fe997f7d0d0e15ef908069727abaf9de55841be3f3c97348b",
        file: "linux-firmware-20261124-amdgpu-gc_11_5_1_pfp.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-5-1-rlc-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_5_1_rlc.bin",
        sha256: "92731ecabbeb77865fb71787b4268dc738a58779f1190bdc2056482cb88a08f6",
        file: "linux-firmware-20261124-amdgpu-gc_11_5_1_rlc.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-psp-14-0-1-ta-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/psp_14_0_1_ta.bin",
        sha256: "f4a2687e1cd940b016e308bc87b9b840f845526d9ef21147416d89c1c72a7944",
        file: "linux-firmware-20261124-amdgpu-psp_14_0_1_ta.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-psp-14-0-1-toc-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/psp_14_0_1_toc.bin",
        sha256: "c629a9996fbdd487bd08d7d163fc953e03d197faee56d0984b7ca9875de25cb0",
        file: "linux-firmware-20261124-amdgpu-psp_14_0_1_toc.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-sdma-6-1-1-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/sdma_6_1_1.bin",
        sha256: "e7b7a23923ab691665e6ad16bbc8431a92f7c049da4b0b19a82c45fba03d4979",
        file: "linux-firmware-20261124-amdgpu-sdma_6_1_1.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-vcn-4-0-6-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/vcn_4_0_6.bin",
        sha256: "4481b9b377bc7c06727032b826456f3e8b9f896792c696de77f9bf8018b164c9",
        file: "linux-firmware-20261124-amdgpu-vcn_4_0_6.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-vcn-4-0-6-1-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/vcn_4_0_6_1.bin",
        sha256: "c5e9a4ef05d3c4afa77c5a8fabe5987bf8272907823ae5463f97e93a818a1566",
        file: "linux-firmware-20261124-amdgpu-vcn_4_0_6_1.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-vpe-6-1-1-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/vpe_6_1_1.bin",
        sha256: "e0422f7fccecd2e33ca1b1c58ed188230ea67f9c957ba73fa57ef80df64ead51",
        file: "linux-firmware-20261124-amdgpu-vpe_6_1_1.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-dcn-3-1-4-dmcub-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/dcn_3_1_4_dmcub.bin",
        sha256: "454d3eb73045d0a46f9014c42c76df9e65ae9e5da45b8c331584443fe49a8516",
        file: "linux-firmware-20261124-amdgpu-dcn_3_1_4_dmcub.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-0-1-imu-source",
        aliases: &[],
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_0_1_imu.bin",
        sha256: "ac71f4eec713fc35b4a1fe27531e3eb04edd81eeac2cef64df01ac50d8510805",
        file: "linux-firmware-20261124-amdgpu-gc_11_0_1_imu.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-0-1-mes1-source",
        aliases: &[],
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_0_1_mes1.bin",
        sha256: "3a8b60ea88b7adbbc71da0ddee0370d5d65c1d66186fd4f4ba9d16a854b24db8",
        file: "linux-firmware-20261124-amdgpu-gc_11_0_1_mes1.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-0-1-mes-2-source",
        aliases: &[],
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_0_1_mes_2.bin",
        sha256: "962f56c7e661479e3cabf89c1fcd6344f10cfa8b8d1f672fc445bb21414c1392",
        file: "linux-firmware-20261124-amdgpu-gc_11_0_1_mes_2.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-0-1-me-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_0_1_me.bin",
        sha256: "62c5e749ad848941e5d8b85f66eeb2b969ee82919724dfd94dbf6e354be8befc",
        file: "linux-firmware-20261124-amdgpu-gc_11_0_1_me.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-0-1-mec-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_0_1_mec.bin",
        sha256: "b0a4006b3934adc1d7996e6d901206dea37203b4839debe4a5ed4e393a615cbb",
        file: "linux-firmware-20261124-amdgpu-gc_11_0_1_mec.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-0-1-pfp-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_0_1_pfp.bin",
        sha256: "449c72cae1c57838185197ad4003aeee7ccbdba892a28bb2624d9e85f57a2df1",
        file: "linux-firmware-20261124-amdgpu-gc_11_0_1_pfp.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-gc-11-0-1-rlc-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/gc_11_0_1_rlc.bin",
        sha256: "5f07dc1f0a75ecd9cb56d805ea869184a50ed9e43d811ebf833b8906534650ef",
        file: "linux-firmware-20261124-amdgpu-gc_11_0_1_rlc.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-asd-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_asd.bin",
        sha256: "ebe32baa51bc1fa04dc4df6d7e1f90a3ebb6b0e8931aeb40fc838e0ba2e2c192",
        file: "linux-firmware-20261124-amdgpu-green_sardine_asd.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-ce-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_ce.bin",
        sha256: "3bba10cff48ec51eb63e78078456596258c9fea2e8b38d91d02be66c0aca70fd",
        file: "linux-firmware-20261124-amdgpu-green_sardine_ce.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-dmcub-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_dmcub.bin",
        sha256: "1c9d74c58dd14dacd6d4a330dcf9820b2263d6a7d39fa54c826636a797b4b6a8",
        file: "linux-firmware-20261124-amdgpu-green_sardine_dmcub.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-me-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_me.bin",
        sha256: "671af908c8d631e659895d62db2e6bffc1d2c87d6db4c08246be0216f468fb9c",
        file: "linux-firmware-20261124-amdgpu-green_sardine_me.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-mec-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_mec.bin",
        sha256: "0e4c6712f75af494c3fd70386bc07739cab3aafd77c4fe8efb46c0bc1ae4eba6",
        file: "linux-firmware-20261124-amdgpu-green_sardine_mec.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-pfp-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_pfp.bin",
        sha256: "94e1474b3c8d422e35661d2d584297d891464c173ebf4ad45536277bdf7bdcdc",
        file: "linux-firmware-20261124-amdgpu-green_sardine_pfp.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-rlc-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_rlc.bin",
        sha256: "66f4397c2e9d19af245f9da290c8678eb1a51cc815fa7864a9383c2cd0db319d",
        file: "linux-firmware-20261124-amdgpu-green_sardine_rlc.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-sdma-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_sdma.bin",
        sha256: "cba8658ea950a99115ca46ee88c9622240632a0ca1731abbcd18b6d9be9e09de",
        file: "linux-firmware-20261124-amdgpu-green_sardine_sdma.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-ta-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_ta.bin",
        sha256: "53ad33b376b85b90f858c8cc3b4bc6c709135b4bd37340ed69b1f00fecd6626b",
        file: "linux-firmware-20261124-amdgpu-green_sardine_ta.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-green-sardine-vcn-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/green_sardine_vcn.bin",
        sha256: "5b32a9f1ee1176babe56910fa1fa52df938b60665febbeab1ce0ee38cb4d5c98",
        file: "linux-firmware-20261124-amdgpu-green_sardine_vcn.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-psp-13-0-4-ta-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/psp_13_0_4_ta.bin",
        sha256: "f4a2687e1cd940b016e308bc87b9b840f845526d9ef21147416d89c1c72a7944",
        file: "linux-firmware-20261124-amdgpu-psp_13_0_4_ta.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-psp-13-0-4-toc-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/psp_13_0_4_toc.bin",
        sha256: "11e3529d748e2b6b204681183360a6ead80665b8deda996dfcf35973f789fc3d",
        file: "linux-firmware-20261124-amdgpu-psp_13_0_4_toc.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-sdma-6-0-1-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/sdma_6_0_1.bin",
        sha256: "708c2c2c45262c98ebe8e34e32c3f1ce8eb5b007bab560c9ea9b576a8e4d6768",
        file: "linux-firmware-20261124-amdgpu-sdma_6_0_1.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-vcn-4-0-2-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amdgpu/vcn_4_0_2.bin",
        sha256: "5633a5212d41e1f3932c1e7e630b1f2c8c4d27bc53ce8149c3be75d1d832053c",
        file: "linux-firmware-20261124-amdgpu-vcn_4_0_2.bin",
    },
    PinDef {
        key: "linux-firmware-amdgpu-license-source",
        aliases: &[],
        version: "20261124",
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/LICENSES/LICENSE.amdgpu",
        sha256: "572872598565dc3513470de971a32bf9db301f47afeef3636345eadae33b2eee",
        file: "linux-firmware-20261124-amdgpu-LICENSE.amdgpu",
    },
    PinDef {
        key: "linux-firmware-ath11k-wcn6855-amss-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"): linux-firmware's
        // files for the Qualcomm WCN6855 Wi-Fi at its 20261124 tag, which the
        // device-firmware recipe carries unmodified for ath11k to hand to the
        // device.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath11k/WCN6855/hw2.0/amss.bin",
        sha256: "e12b23ddc4b8d2d2a10a651a5d6fdcd00f60fcae884d2cf5dad17627211fcdfd",
        file: "linux-firmware-20261124-ath11k-WCN6855-hw2.0-amss.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath11k-wcn6855-board-2-source",
        aliases: &[],
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath11k/WCN6855/hw2.0/board-2.bin",
        sha256: "3a92de58509ee13d417241a6b17be446fa3b0fa938c4cbd8492b1be25ae0f4a7",
        file: "linux-firmware-20261124-ath11k-WCN6855-hw2.0-board-2.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath11k-wcn6855-m3-source",
        aliases: &[],
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath11k/WCN6855/hw2.0/m3.bin",
        sha256: "0c590881870d0e6e98fc7d393ce05690e09287933b1b535e935bf5d98b77713f",
        file: "linux-firmware-20261124-ath11k-WCN6855-hw2.0-m3.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath11k-wcn6855-notice-source",
        aliases: &[],
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath11k/WCN6855/hw2.0/Notice.txt",
        sha256: "770720d03de70ff503c6d9bb6f6932fc7833d078647fe8352c6d5d49d44bbc5f",
        file: "linux-firmware-20261124-ath11k-WCN6855-hw2.0-Notice.txt",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath11k-wcn6855-regdb-source",
        aliases: &[],
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath11k/WCN6855/hw2.0/regdb.bin",
        sha256: "e1b774b1feda4cab01f5a26089124059539fc31544ac34129dce45c8ff26d645",
        file: "linux-firmware-20261124-ath11k-WCN6855-hw2.0-regdb.bin",
        version: "20261124",
    },
    PinDef {
        key: "intel-microcode-source",
        aliases: &[],
        // CPU microcode (TRUST.md "CPU microcode"): Intel's release tree at its
        // tag. Only the licence and intel-ucode/ are read, not with-caveats/.
        url: "https://github.com/intel/Intel-Linux-Processor-Microcode-Data-Files/archive/refs/tags/microcode-20261110.tar.gz",
        sha256: "989a5cd345808babee491da69ed80ae5741697bc87743a71d0ba611f3fd6afa5",
        file: "intel-microcode-20261110.tar.gz",
        version: "20261110",
    },
    PinDef {
        key: "linux-firmware-amd-ucode-source",
        aliases: &[],
        // CPU microcode (TRUST.md "CPU microcode"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amd-ucode/microcode_amd.bin",
        sha256: "8a9d9e8b788e31e61cddc03cb1eeab5db99e0f667128943ff0780e6437d2e43e",
        file: "linux-firmware-20261124-amd-ucode-microcode_amd.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-amd-ucode-fam15h-source",
        aliases: &[],
        // CPU microcode (TRUST.md "CPU microcode"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amd-ucode/microcode_amd_fam15h.bin",
        sha256: "9d4a668410e72a4bdb86dc23e4261eca04daa83456ada02504115223f356981a",
        file: "linux-firmware-20261124-amd-ucode-microcode_amd_fam15h.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-amd-ucode-fam16h-source",
        aliases: &[],
        // CPU microcode (TRUST.md "CPU microcode"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amd-ucode/microcode_amd_fam16h.bin",
        sha256: "e02ad653b39c975d6c52674b50f23727bb6706bab7b4e5b391a4ce229e7ff121",
        file: "linux-firmware-20261124-amd-ucode-microcode_amd_fam16h.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-amd-ucode-fam17h-source",
        aliases: &[],
        // CPU microcode (TRUST.md "CPU microcode"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amd-ucode/microcode_amd_fam17h.bin",
        sha256: "966e4b796ec689c618868d08f8a37f347b0e7bfce4ae9df793e08471d363b7d0",
        file: "linux-firmware-20261124-amd-ucode-microcode_amd_fam17h.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-amd-ucode-fam19h-source",
        aliases: &[],
        // CPU microcode (TRUST.md "CPU microcode"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amd-ucode/microcode_amd_fam19h.bin",
        sha256: "c614d6db8056c5c67a9189b225124127d56990a190305bcb3927d50e132de7dd",
        file: "linux-firmware-20261124-amd-ucode-microcode_amd_fam19h.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-amd-ucode-fam1ah-source",
        aliases: &[],
        // CPU microcode (TRUST.md "CPU microcode"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/amd-ucode/microcode_amd_fam1ah.bin",
        sha256: "a6b22566f5aac770bdeae5610d417ee35ffd4af13eeaa624a2995f57e2d5b274",
        file: "linux-firmware-20261124-amd-ucode-microcode_amd_fam1ah.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-amd-ucode-license-source",
        aliases: &[],
        // The licence WHENCE names for AMD's microcode.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/LICENSES/LICENSE.amd-ucode",
        sha256: "2103bd999f77522c5ab5fd35df0579ed00e2a6b885f6f8ebd444e97ffa482991",
        file: "linux-firmware-20261124-LICENSE.amd-ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-6000g2a-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-6000g2a-6.ucode",
        sha256: "9c435c7f413ff2ff1320604c68beb6e8239bb93522dc4b7c02c8cc94a393d88a",
        file: "linux-firmware-20261124-iwlwifi-6000g2a-6.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-7260-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-7260-17.ucode",
        sha256: "5d81a6003df0228a497ad27f916ba2c979614b4c439b0f45a5f2873dc0607fe8",
        file: "linux-firmware-20261124-iwlwifi-7260-17.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-7265-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-7265-17.ucode",
        sha256: "91f699308f102a9ed90217d813bfdb355464ece958a4f8ac96bba5e9d77fe870",
        file: "linux-firmware-20261124-iwlwifi-7265-17.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-7265d-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-7265D-29.ucode",
        sha256: "c52bcaa0595f64d5fb32b7db3dd4b832ea7bf78f1037bcafc19d9c0f5c5c617e",
        file: "linux-firmware-20261124-iwlwifi-7265D-29.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-3160-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-3160-17.ucode",
        sha256: "0e893c1ed74c3186047508e93442b2d71a07dd5fac00d9dbdb68f34407d7be14",
        file: "linux-firmware-20261124-iwlwifi-3160-17.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-3168-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-3168-29.ucode",
        sha256: "3afae7bf4bb5fbb83a895ec7ad097b9fd20b7d8794f405c2823cbea5284e65c3",
        file: "linux-firmware-20261124-iwlwifi-3168-29.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-8000c-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-8000C-36.ucode",
        sha256: "479931721f5e168d69d67c297c11738acd75da390adb94f96030a1055f4cf57a",
        file: "linux-firmware-20261124-iwlwifi-8000C-36.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-8265-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-8265-36.ucode",
        sha256: "1336afcd028ed094d1fe33893c84c273bb5711be52970040344a75a12f276d56",
        file: "linux-firmware-20261124-iwlwifi-8265-36.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-9000-pu-b0-jf-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-9000-pu-b0-jf-b0-46.ucode",
        sha256: "9a0c5d938646942f9798e6212579c25771e4bb44301cd409b82abe361ca2c3e0",
        file: "linux-firmware-20261124-iwlwifi-9000-pu-b0-jf-b0-46.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-9260-th-b0-jf-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-9260-th-b0-jf-b0-46.ucode",
        sha256: "05f4c12514fddfd56fea660b3d2eb6b6e6f4a87a324d5d40464050312ddca911",
        file: "linux-firmware-20261124-iwlwifi-9260-th-b0-jf-b0-46.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-cc-a0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-cc-a0-77.ucode",
        sha256: "19db22bb74427b2be3490ea3dcd19f1a4f1821233c9bfdec822be5a10cf8d335",
        file: "linux-firmware-20261124-iwlwifi-cc-a0-77.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-qu-b0-hr-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-Qu-b0-hr-b0-77.ucode",
        sha256: "5e53c77a19f0cfabe039541bad814f90f47a6fec75ca6e3274610167c25897de",
        file: "linux-firmware-20261124-iwlwifi-Qu-b0-hr-b0-77.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-qu-c0-hr-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-Qu-c0-hr-b0-77.ucode",
        sha256: "71bfd1f64299dcc32a6b3ff068a3b7c189f56a78d9d90add4b79cd463506700e",
        file: "linux-firmware-20261124-iwlwifi-Qu-c0-hr-b0-77.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-quz-a0-hr-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-QuZ-a0-hr-b0-77.ucode",
        sha256: "8f1b9bb98739a402d8414b7855b2c42256550ede329d06947d0f431f538dde77",
        file: "linux-firmware-20261124-iwlwifi-QuZ-a0-hr-b0-77.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-qu-b0-jf-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-Qu-b0-jf-b0-77.ucode",
        sha256: "c7fb1927e212139f866caeea7994b6ca201c28f70164b37add9072a0ba1be131",
        file: "linux-firmware-20261124-iwlwifi-Qu-b0-jf-b0-77.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-qu-c0-jf-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-Qu-c0-jf-b0-77.ucode",
        sha256: "e4a8cd2e56a522187ee151c1ced152a5e705fd9a138423ad202ff75ba4062b43",
        file: "linux-firmware-20261124-iwlwifi-Qu-c0-jf-b0-77.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-quz-a0-jf-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-QuZ-a0-jf-b0-77.ucode",
        sha256: "6b9013d1c9987042ad6a62e28a8e142c8a1f0348d783176a290be549d8902262",
        file: "linux-firmware-20261124-iwlwifi-QuZ-a0-jf-b0-77.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-ty-a0-gf-a0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-ty-a0-gf-a0-89.ucode",
        sha256: "ecea9a005669b81279eef906bfdd62cd8a0356e73dfa01901a16b3aae4356dc8",
        file: "linux-firmware-20261124-iwlwifi-ty-a0-gf-a0-89.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-so-a0-gf-a0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-so-a0-gf-a0-89.ucode",
        sha256: "fb3025e8033cd3e5a2872f3edbd475dc7d8a046041def6aae01e8db8cc6f3795",
        file: "linux-firmware-20261124-iwlwifi-so-a0-gf-a0-89.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-so-a0-hr-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-so-a0-hr-b0-89.ucode",
        sha256: "fc1e02f1e7e30775cd2d2d09638657c2a4ce66ffb0b44c2c6a5c87c55daacea4",
        file: "linux-firmware-20261124-iwlwifi-so-a0-hr-b0-89.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-ma-b0-gf-a0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-ma-b0-gf-a0-89.ucode",
        sha256: "fd745741f4b9d722cfdc313747f04b4375c1e30370b97de59e2e9712e151822e",
        file: "linux-firmware-20261124-iwlwifi-ma-b0-gf-a0-89.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-ma-b0-gf4-a0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-ma-b0-gf4-a0-89.ucode",
        sha256: "f1e9c41b3d193b5eaf197f372ab0c031d962b6be59047c456cf4651d7f1aad20",
        file: "linux-firmware-20261124-iwlwifi-ma-b0-gf4-a0-89.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-ma-b0-hr-b0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-ma-b0-hr-b0-89.ucode",
        sha256: "50e64cc84d5e993745e12014b8842aed2d7dd22f5b01631e3672169fc81a1090",
        file: "linux-firmware-20261124-iwlwifi-ma-b0-hr-b0-89.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-gl-c0-fm-c0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-gl-c0-fm-c0-c107.ucode",
        sha256: "cb33a383c65f3bc3bb19db319f50eedcae07c2ea2e53bfb4c88173d0b51144ed",
        file: "linux-firmware-20261124-iwlwifi-gl-c0-fm-c0-c107.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-bz-b0-fm-c0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-bz-b0-fm-c0-c107.ucode",
        sha256: "75117e1bc7139e1aae3aff8af24a1118ad3f286e9473b547bedfde29868044d1",
        file: "linux-firmware-20261124-iwlwifi-bz-b0-fm-c0-c107.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-sc-a0-fm-c0-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-sc-a0-fm-c0-c107.ucode",
        sha256: "57ba546820b2ebb7f9ab2e6949855b42fddad9ae002bed38192c6651de1013a6",
        file: "linux-firmware-20261124-iwlwifi-sc-a0-fm-c0-c107.ucode",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-ty-a0-gf-a0-pnvm-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-ty-a0-gf-a0.pnvm",
        sha256: "9ec7f36114c68d518f6c34212c3e7959ff60be0d1fae8e774a70cf6d9b7159fd",
        file: "linux-firmware-20261124-iwlwifi-ty-a0-gf-a0.pnvm",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-so-a0-gf-a0-pnvm-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-so-a0-gf-a0.pnvm",
        sha256: "1597d11ad821a8e0c313c8bcac6201522407b10f60c78740bc057fac7f148d62",
        file: "linux-firmware-20261124-iwlwifi-so-a0-gf-a0.pnvm",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-ma-b0-gf-a0-pnvm-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-ma-b0-gf-a0.pnvm",
        sha256: "9d540dde17b8fce6bc08d39ac7745bafa724b6d49825c745aeb5650223424d98",
        file: "linux-firmware-20261124-iwlwifi-ma-b0-gf-a0.pnvm",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-ma-b0-gf4-a0-pnvm-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/intel/iwlwifi/iwlwifi-ma-b0-gf4-a0.pnvm",
        sha256: "f67a4dafc74d0b2dda9df866b65288834cc11a9a278be3ef585b3b57089db1c7",
        file: "linux-firmware-20261124-iwlwifi-ma-b0-gf4-a0.pnvm",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7921-wm-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/WIFI_RAM_CODE_MT7961_1.bin",
        sha256: "b94217a951518a9c14095765f367bc5dd7698f2dc033941d6f18fc2ebd6a2ab9",
        file: "linux-firmware-20261124-mediatek-WIFI_RAM_CODE_MT7961_1.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7921-rom-patch-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/WIFI_MT7961_patch_mcu_1_2_hdr.bin",
        sha256: "a276c06c2b772adb50b86639d33c82824ff4c21d617feb78caea74c040b873f6",
        file: "linux-firmware-20261124-mediatek-WIFI_MT7961_patch_mcu_1_2_hdr.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7922-wm-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/WIFI_RAM_CODE_MT7922_1.bin",
        sha256: "ae4dab06cc1849682e254fe97183ed093c51382baca9b3f8a00fd6809ab71884",
        file: "linux-firmware-20261124-mediatek-WIFI_RAM_CODE_MT7922_1.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7922-rom-patch-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/WIFI_MT7922_patch_mcu_1_1_hdr.bin",
        sha256: "5356256c3a361ce6a06165f67cb01b55aecaac0e2f8d2d9cbde6312c4cf1a91c",
        file: "linux-firmware-20261124-mediatek-WIFI_MT7922_patch_mcu_1_1_hdr.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7925-wm-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/mt7925/WIFI_RAM_CODE_MT7925_1_1.bin",
        sha256: "329c0e27f780550789e4eba47452731b1723f69f9e67f525d0e50bf3cd2978ac",
        file: "linux-firmware-20261124-mediatek-mt7925-WIFI_RAM_CODE_MT7925_1_1.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7925-rom-patch-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/mt7925/WIFI_MT7925_PATCH_MCU_1_1_hdr.bin",
        sha256: "67ff85f1a39d1a100a51abd8e2a26edd2f198d7052514b6b8981948b231e5016",
        file: "linux-firmware-20261124-mediatek-mt7925-WIFI_MT7925_PATCH_MCU_1_1_hdr.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7920-wm-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/WIFI_RAM_CODE_MT7961_1a.bin",
        sha256: "3edec74ffe341b917e7fa4ddb2b68851411f2416555f10619a5900fa4b141e6c",
        file: "linux-firmware-20261124-mediatek-WIFI_RAM_CODE_MT7961_1a.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7920-rom-patch-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/WIFI_MT7961_patch_mcu_1a_2_hdr.bin",
        sha256: "a766c4e39815e554c80ce5b1596095ff283a60db93356679fecd6494f71cee23",
        file: "linux-firmware-20261124-mediatek-WIFI_MT7961_patch_mcu_1a_2_hdr.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7902-wm-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/WIFI_RAM_CODE_MT7902_1.bin",
        sha256: "b5958ac72c71fb8405e080f52d378d02b484812b9f1010c8843727056bbfc998",
        file: "linux-firmware-20261124-mediatek-WIFI_RAM_CODE_MT7902_1.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-mt7902-rom-patch-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/mediatek/WIFI_MT7902_patch_mcu_1_1_hdr.bin",
        sha256: "d73ba9e982f781221a2b9f10c42031f20a9dce046929fc0d55c791a417efe30a",
        file: "linux-firmware-20261124-mediatek-WIFI_MT7902_patch_mcu_1_1_hdr.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-rtw88-rtw8822c-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/rtw88/rtw8822c_fw.bin",
        sha256: "3deecb31210986d98cdbfb000391e08d602a6eee4ffc883969faa2b907ab03ba",
        file: "linux-firmware-20261124-rtw88-rtw8822c_fw.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-rtw88-rtw8822c-wow-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/rtw88/rtw8822c_wow_fw.bin",
        sha256: "6717fc6ff426a74571ac4f04cd9698fb2f356012c05c58aa64cf21ceb6b958a2",
        file: "linux-firmware-20261124-rtw88-rtw8822c_wow_fw.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-rtw88-rtw8821c-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/rtw88/rtw8821c_fw.bin",
        sha256: "2ef409bc418549fcf294061dd0cae1fc22fd9da79b60524950b25de18732f3f0",
        file: "linux-firmware-20261124-rtw88-rtw8821c_fw.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-rtw88-rtw8822b-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/rtw88/rtw8822b_fw.bin",
        sha256: "a72da690597bfa99d8eb6fc2ab090d18d8ad92ac2befd35db1c9e3662d8d8418",
        file: "linux-firmware-20261124-rtw88-rtw8822b_fw.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-rtw89-rtw8852a-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/rtw89/rtw8852a_fw-1.bin",
        sha256: "fdb5513cf7372440d7980a61aa4b753b192b056734a978458ae4a4ef7f4b2c1e",
        file: "linux-firmware-20261124-rtw89-rtw8852a_fw-1.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-rtw89-rtw8852b-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/rtw89/rtw8852b_fw-2.bin",
        sha256: "0b8b054e2e4ac0a5643bb13ad4618d0f1f369a02720602afb9ff0c8ec987aaba",
        file: "linux-firmware-20261124-rtw89-rtw8852b_fw-2.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-rtw89-rtw8852c-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/rtw89/rtw8852c_fw-2.bin",
        sha256: "b370e235c09816cde0ef466729a2c7b89fd8056a2a3fad8d1c1261026a57425f",
        file: "linux-firmware-20261124-rtw89-rtw8852c_fw-2.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath10k-qca6174-firmware-6-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath10k/QCA6174/hw3.0/firmware-6.bin",
        sha256: "04d3bad5efa3f9fbe3ba53fd3e25fa9b0585ed227eea8111303b4e08861f979d",
        file: "linux-firmware-20261124-ath10k-QCA6174-hw3.0-firmware-6.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath10k-qca6174-board-2-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath10k/QCA6174/hw3.0/board-2.bin",
        sha256: "66e83dde1c9af535df1fcd17c72971a96a263357300e921b358d35a353227d60",
        file: "linux-firmware-20261124-ath10k-QCA6174-hw3.0-board-2.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath10k-qca6174-board-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath10k/QCA6174/hw3.0/board.bin",
        sha256: "1a8d225818b46986fc4f615594fbe448fa820618590d6902c8f844bb37cda667",
        file: "linux-firmware-20261124-ath10k-QCA6174-hw3.0-board.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath12k-wcn7850-amss-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath12k/WCN7850/hw2.0/amss.bin",
        sha256: "43aadfd3df887f27de74020273aee484bac6a31dd53068f91baf2a9b094d6a68",
        file: "linux-firmware-20261124-ath12k-WCN7850-hw2.0-amss.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath12k-wcn7850-m3-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath12k/WCN7850/hw2.0/m3.bin",
        sha256: "0e72f44df7defc269fe92dcea25d4d409046c04b77d41c510c52879b3dfc1055",
        file: "linux-firmware-20261124-ath12k-WCN7850-hw2.0-m3.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath12k-wcn7850-board-2-source",
        aliases: &[],
        // Device firmware (TRUST.md "Device firmware"), at linux-firmware's tag.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath12k/WCN7850/hw2.0/board-2.bin",
        sha256: "6a98237c743d864773a547e81e23f0c6dc721dcd7331926bee7381e2152e00fd",
        file: "linux-firmware-20261124-ath12k-WCN7850-hw2.0-board-2.bin",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-iwlwifi-license-source",
        aliases: &[],
        // A notice linux-firmware's WHENCE names for Wi-Fi firmware.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/LICENSES/LICENCE.iwlwifi_firmware",
        sha256: "16d5040c7cf851fc693b7542e20870935b99802533ea1bfd231c377a2305e5c5",
        file: "linux-firmware-20261124-LICENCE.iwlwifi_firmware",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-mt76-license-source",
        aliases: &[],
        // A notice linux-firmware's WHENCE names for Wi-Fi firmware.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/LICENSES/LICENCE.mediatek",
        sha256: "a90d3f66704d85889945fec5525ea77622549da83aced1aac99828383f8f1805",
        file: "linux-firmware-20261124-LICENCE.mediatek",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-rtw-license-source",
        aliases: &[],
        // A notice linux-firmware's WHENCE names for Wi-Fi firmware.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/LICENSES/LICENCE.rtlwifi_firmware.txt",
        sha256: "a61351665b4f264f6c631364f85b907d8f8f41f8b369533ef4021765f9f3b62e",
        file: "linux-firmware-20261124-LICENCE.rtlwifi_firmware.txt",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath10k-qca6174-notice-source",
        aliases: &[],
        // A notice linux-firmware's WHENCE names for Wi-Fi firmware.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath10k/QCA6174/hw3.0/notice_ath10k_firmware-6.txt",
        sha256: "8ce5c6ea0542bf4aac31fc3ae16a39792ad22d0eae4543063fac56fb3380f021",
        file: "linux-firmware-20261124-ath10k-QCA6174-hw3.0-notice_ath10k_firmware-6.txt",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-ath12k-wcn7850-notice-source",
        aliases: &[],
        // A notice linux-firmware's WHENCE names for Wi-Fi firmware.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/ath12k/WCN7850/hw2.0/Notice.txt",
        sha256: "515bf4c9d620a87458e4447fe01a0e9bc384d1c3e0037cc4c3d2037b1ff25525",
        file: "linux-firmware-20261124-ath12k-WCN7850-hw2.0-Notice.txt",
        version: "20261124",
    },
    PinDef {
        key: "linux-firmware-qualcomm-atheros-license-source",
        aliases: &[],
        // The licence WHENCE names for those files, which the image ships
        // through `device-firmware`.
        url: "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/LICENSES/LICENSE.QualcommAtheros_ath10k",
        sha256: "337a55102138d7baa143ee4a4c6c91693e0113fece35d380b2a12109e8c23b3f",
        file: "linux-firmware-20261124-LICENSE.QualcommAtheros_ath10k",
        version: "20261124",
    },
    PinDef {
        key: "linux-kernel-source",
        aliases: &[],
        // The bootable kernel; libc's UAPI headers come from its own recipe.
        url: "https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-7.3.11.tar.xz",
        sha256: "8113b22d40f3b971283e134e5c666b3ad7f3874d9c1e9bbc0356ca3ff6cfc65e",
        file: "linux-7.3.11.tar.xz",
        version: "7.3.11",
    },
    PinDef {
        key: "openssh-x86-64-source",
        aliases: &[],
        // OpenSSH Portable 10.6p2, td-ssh-test's peer and in no image. The recipe
        // builds only what that check drives (ssh, ssh-keygen, sshd and its two
        // helpers), without libcrypto or zlib.
        url: "https://cdn.openbsd.org/pub/OpenBSD/OpenSSH/portable/openssh-10.6p2.tar.gz",
        sha256: "9ae44872090cf2f06b3cf9ff147e7f16f309671340763ed2f99248398ae29d5b",
        file: "openssh-10.6p2.tar.gz",
        version: "10.6p2",
    },
    PinDef {
        // C2SP's certificate path cases, Apache-2.0: data td-x509-test alone
        // reads (TRUST.md, "Pinned upstream data"). At commit 815c1fbd1e84.
        key: "x509-limbo-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/C2SP/x509-limbo/815c1fbd1e84768bfb7d4b830f358a3e234a0901/limbo.json",
        sha256: "5251fb2c621b3d3e46fb2ed618ee4a93097751479eb2d234306d487d99fac540",
        file: "x509-limbo-2026-12-22.json",
        version: "2026-12-22",
    },
    PinDef {
        // BoringSSL's test suite, Apache-2.0: td-tls-suite alone reads two of
        // its directories (TRUST.md, "Debian test peers"). The commit is tag
        // 0.20261208.0.
        key: "boringssl-suite-source",
        aliases: &[],
        url: "https://github.com/google/boringssl/archive/c7106ddc0d6b65b3bfbc82513f521ab7f53dbe94.tar.gz",
        sha256: "e3ed4bc03507ba4108d366dcca8708285eae4bd803cfb5c7af6cf229d3c8f4b2",
        file: "boringssl-0.20261208.0.tar.gz",
        version: "0.20261208.0",
    },
    PinDef {
        // Debian's own builds, for td-tls-test and td-tls-suite alone (TRUST.md,
        // "Debian test peers"): the rows of test-peers.lock, in its order.
        key: "test-peer-golang-1.27-go",
        aliases: &[],
        url: "https://snapshot.debian.org/archive/debian/20261223T000000Z/pool/main/g/golang-1.27/golang-1.27-go_1.27.5-1~bpo13+1_amd64.deb",
        sha256: "256d725eb0622c0dfb2468c8367674185f21c43a8cd54c3bfcefa28093db8faa",
        file: "golang-1.27-go_1.27.5-1~bpo13+1_amd64.deb",
        version: "1.27.5-1~bpo13+1",
    },
    PinDef {
        key: "test-peer-golang-1.27-src",
        aliases: &[],
        url: "https://snapshot.debian.org/archive/debian/20261223T000000Z/pool/main/g/golang-1.27/golang-1.27-src_1.27.5-1~bpo13+1_all.deb",
        sha256: "e6066cf1a21e4382f1ae50fe96065357666c2a2cddc44323d2090bd58176c1d6",
        file: "golang-1.27-src_1.27.5-1~bpo13+1_all.deb",
        version: "1.27.5-1~bpo13+1",
    },
    PinDef {
        key: "test-peer-golang-golang-x-crypto-dev",
        aliases: &[],
        url: "https://snapshot.debian.org/archive/debian/20261223T000000Z/pool/main/g/golang-go.crypto/golang-golang-x-crypto-dev_0.57.0-2~bpo13+1_all.deb",
        sha256: "8528e8cf6bffc98fa8f377b497fd79592868dfa12281c79ae9a0e7863cc0e21f",
        file: "golang-golang-x-crypto-dev_0.57.0-2~bpo13+1_all.deb",
        version: "0.57.0-2~bpo13+1",
    },
    PinDef {
        key: "test-peer-golang-golang-x-sys-dev",
        aliases: &[],
        url: "https://snapshot.debian.org/archive/debian/20261223T000000Z/pool/main/g/golang-golang-x-sys/golang-golang-x-sys-dev_0.50.0+dfsg-1~bpo13+1_all.deb",
        sha256: "f791a52175a6a8387ac4a5490dabf283b5d3de657e9f9558efdbc6ea9679c79c",
        file: "golang-golang-x-sys-dev_0.50.0+dfsg-1~bpo13+1_all.deb",
        version: "0.50.0+dfsg-1~bpo13+1",
    },
    PinDef {
        key: "test-peer-golang-golang-x-term-dev",
        aliases: &[],
        url: "https://snapshot.debian.org/archive/debian/20261223T000000Z/pool/main/g/golang-golang-x-term/golang-golang-x-term-dev_0.48.0-1~bpo13+1_all.deb",
        sha256: "bd9c2354c1517f94f567bf00d80ec79820237ae60d20d34278475a098d637cc2",
        file: "golang-golang-x-term-dev_0.48.0-1~bpo13+1_all.deb",
        version: "0.48.0-1~bpo13+1",
    },
    PinDef {
        key: "test-peer-golang-golang-x-text-dev",
        aliases: &[],
        url: "https://snapshot.debian.org/archive/debian/20261223T000000Z/pool/main/g/golang-golang-x-text/golang-golang-x-text-dev_0.44.0-1~bpo13+1_all.deb",
        sha256: "bb0fd8e24219cf20ba4a3b88c322221492a1f86859e64234303491d5ad61a5d1",
        file: "golang-golang-x-text-dev_0.44.0-1~bpo13+1_all.deb",
        version: "0.44.0-1~bpo13+1",
    },
    PinDef {
        key: "test-peer-openssl",
        aliases: &[],
        url: "https://snapshot.debian.org/archive/debian-security/20261223T000000Z/pool/updates/main/o/openssl/openssl_3.5.10-1~deb13u1_amd64.deb",
        sha256: "e525d011b6f9911b831260b9204e421c0fc1c3bf007b0070d4928ee7f7f4b890",
        file: "openssl_3.5.10-1~deb13u1_amd64.deb",
        version: "3.5.10-1~deb13u1",
    },
    PinDef {
        key: "ovmf-code-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/qemu/qemu/v11.2.0/pc-bios/edk2-x86_64-code.fd.bz2",
        sha256: "d914d82a64328dcc1ae6f775d648e67642ed8a5b3486fd223866a45fa3eb2430",
        file: "qemu-11.2.0-edk2-x86_64-code.fd.bz2",
        version: "11.2.0",
    },
    PinDef {
        key: "ovmf-vars-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/qemu/qemu/v11.1.4/pc-bios/edk2-i386-vars.fd.bz2",
        sha256: "83470f393b9a200838b2292a65ca5708a109005d65a6422f3fa23cb21c8179b9",
        file: "qemu-11.1.4-edk2-i386-vars.fd.bz2",
        version: "11.1.4",
    },
    PinDef {
        key: "ovmf-notice-source",
        aliases: &[],
        url: "https://raw.githubusercontent.com/qemu/qemu/v11.2.0/pc-bios/edk2-licenses.txt",
        sha256: "1ddeaed2e7d2e9ecb960bdfc1b8ee45387aff70d056d985d145949af3951657c",
        file: "qemu-11.2.0-edk2-licenses.txt",
        version: "11.2.0",
    },
    PinDef {
        key: "ripgrep-seed-source",
        aliases: &[],
        // The upstream x86-64 musl release is a static PIE and is admitted only
        // as the first sandboxed-application seed. It is never a build tool.
        url: "https://github.com/BurntSushi/ripgrep/releases/download/16.0.0/ripgrep-16.0.0-x86_64-unknown-linux-musl.tar.gz",
        sha256: "54268ab4643c00a290a29b0086066d64b3f56236dd805ec64629a86f9bd29fd0",
        file: "ripgrep-16.0.0-x86_64-unknown-linux-musl.tar.gz",
        version: "16.0.0",
    },
    PinDef {
        key: "ripgrep-source",
        aliases: &[],
        url: "https://static.crates.io/crates/ripgrep/ripgrep-16.0.0.crate",
        sha256: "bc0622e53bb9c097500ebbd2db7f00e4ec332cd1a2432cad3f127ee21655f41b",
        file: "ripgrep-16.0.0.crate",
        version: "16.0.0",
    },
    PinDef {
        key: "rust-rustc-dist",
        aliases: &[],
        // The upstream Rust 1.101.0 release (channel-rust-1.101.0.toml, dated
        // 2026-12-24), retargeted onto td's runtime by `rust-toolchain`.
        url: "https://static.rust-lang.org/dist/2026-12-24/rustc-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        sha256: "e4b015cbd2cc8abd44ab79e97f813e9f6053069ef1cb3093829d2f25e1a6baed",
        file: "rustc-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        version: "1.101.0",
    },
    PinDef {
        key: "rust-std-dist",
        aliases: &[],
        url: "https://static.rust-lang.org/dist/2026-12-24/rust-std-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        sha256: "6114df92459b012144a6cdefd7779549344a115cb145d55541a51cba7719b3b4",
        file: "rust-std-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        version: "1.101.0",
    },
    PinDef {
        key: "rust-cargo-dist",
        aliases: &[],
        url: "https://static.rust-lang.org/dist/2026-12-24/cargo-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        sha256: "3e345d27736d3fd84da125f6d9023c493bceaa3a8a6d5007cb3988a28fbca20e",
        file: "cargo-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        version: "1.101.0",
    },
    PinDef {
        key: "rust-clippy-dist",
        aliases: &[],
        url: "https://static.rust-lang.org/dist/2026-12-24/clippy-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        sha256: "f5c4516c2e69d95a10ee2103d723470654b9b8ab17c499827736df52299ea40f",
        file: "clippy-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        version: "1.101.0",
    },
    PinDef {
        key: "rust-rustfmt-dist",
        aliases: &[],
        url: "https://static.rust-lang.org/dist/2026-12-24/rustfmt-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        sha256: "e7e9e6336f64abfb6931ebf86fe53f0f5a335d9f839b7e0f8e0a50ad2ea98e05",
        file: "rustfmt-1.101.0-x86_64-unknown-linux-gnu.tar.xz",
        version: "1.101.0",
    },
    PinDef {
        key: "tzdata-source",
        aliases: &[],
        // Approved IANA data-only input; compile with the existing td glibc zic.
        url: "https://data.iana.org/time-zones/releases/tzdata2026f.tar.gz",
        sha256: "01b4a91cec5167ed48c11e8ab78f2048cead78ce94b0cafcad0ae8c5a3044d3d",
        file: "tzdata2026f.tar.gz",
        version: "2026f",
    },
    PinDef {
        key: "uutils-source",
        aliases: &[],
        // uutils coreutils 0.13.0 — the read-only-root Rust core userland (#547).
        // The `--auto` source_input pin; the dependency closure is pinned
        // separately by the committed recipes/locks/uutils/Cargo.lock.
        url: "https://static.crates.io/crates/coreutils/coreutils-0.13.0.crate",
        sha256: "0c36f1cd46a6a46d40ccfa4fdcabd0beb3097c5abc1c4357d4bbb5a92bb6224e",
        file: "coreutils-0.13.0.crate",
        version: "0.13.0",
    },
    PinDef {
        key: "zlib-x86-64-source",
        aliases: &[],
        url: "https://github.com/madler/zlib/releases/download/v1.4/zlib-1.4.tar.gz",
        sha256: "02dd159783677a749c04adbdd02b55b8a2bcc7e054f51b76b549199a916ad584",
        file: "zlib-1.4.tar.gz",
        version: "1.4",
    },
];

/// The pins applications/packages.md#the-sandboxed-application-marker marks FOREIGN: a prebuilt
/// payload that is not a bootstrap seed and never becomes one.
///
/// A roster rather than a field on every `PinDef`, for UNSAFE.md's reason — the
/// COUNT is what a reviewer reads, and `foreign: false` written fifty-odd times
/// buries the one entry that matters. The hole a name-keyed roster would
/// otherwise have is the one this workstream has already refused twice, a
/// declaration that reaches nothing reading as enforcement: `every_foreign_name_
/// is_a_pin_key` closes it, and requires a KEY rather than an alias, since
/// marking an alias would leave the canonical key unmarked.
///
/// Adding an entry is a reviewed pin; adding a CLASS of foreign output is a
/// TRUST.md amendment.
const FOREIGN: &[&str] = &["ripgrep-seed-source"];

/// The pins TRUST.md "CPU microcode" admits: the code a host CPU itself loads,
/// signed by its vendor. Unmarked, as device firmware is; the closure query names
/// each. Adding an entry is a reviewed pin.
pub const CPU_MICROCODE: &[&str] = &[
    "intel-microcode-source",
    "linux-firmware-amd-ucode-source",
    "linux-firmware-amd-ucode-fam15h-source",
    "linux-firmware-amd-ucode-fam16h-source",
    "linux-firmware-amd-ucode-fam17h-source",
    "linux-firmware-amd-ucode-fam19h-source",
    "linux-firmware-amd-ucode-fam1ah-source",
];

/// The pins TRUST.md "Device firmware" admits: linux-firmware files a
/// peripheral runs or reads, which `device-firmware` carries unmodified and
/// the host never executes. Unmarked, so no channel refuses them; the closure query
/// names each. Adding an entry is a reviewed pin; firmware the host CPU runs
/// is `CPU_MICROCODE`, and any other belongs to no class.
pub const DEVICE_FIRMWARE: &[&str] = &[
    "linux-firmware-iwlwifi-6000g2a-source",
    "linux-firmware-iwlwifi-7260-source",
    "linux-firmware-iwlwifi-7265-source",
    "linux-firmware-iwlwifi-7265d-source",
    "linux-firmware-iwlwifi-3160-source",
    "linux-firmware-iwlwifi-3168-source",
    "linux-firmware-iwlwifi-8000c-source",
    "linux-firmware-iwlwifi-8265-source",
    "linux-firmware-iwlwifi-9000-pu-b0-jf-b0-source",
    "linux-firmware-iwlwifi-9260-th-b0-jf-b0-source",
    "linux-firmware-iwlwifi-cc-a0-source",
    "linux-firmware-iwlwifi-qu-b0-hr-b0-source",
    "linux-firmware-iwlwifi-qu-c0-hr-b0-source",
    "linux-firmware-iwlwifi-quz-a0-hr-b0-source",
    "linux-firmware-iwlwifi-qu-b0-jf-b0-source",
    "linux-firmware-iwlwifi-qu-c0-jf-b0-source",
    "linux-firmware-iwlwifi-quz-a0-jf-b0-source",
    "linux-firmware-iwlwifi-ty-a0-gf-a0-source",
    "linux-firmware-iwlwifi-so-a0-gf-a0-source",
    "linux-firmware-iwlwifi-so-a0-hr-b0-source",
    "linux-firmware-iwlwifi-ma-b0-gf-a0-source",
    "linux-firmware-iwlwifi-ma-b0-gf4-a0-source",
    "linux-firmware-iwlwifi-ma-b0-hr-b0-source",
    "linux-firmware-iwlwifi-gl-c0-fm-c0-source",
    "linux-firmware-iwlwifi-bz-b0-fm-c0-source",
    "linux-firmware-iwlwifi-sc-a0-fm-c0-source",
    "linux-firmware-iwlwifi-ty-a0-gf-a0-pnvm-source",
    "linux-firmware-iwlwifi-so-a0-gf-a0-pnvm-source",
    "linux-firmware-iwlwifi-ma-b0-gf-a0-pnvm-source",
    "linux-firmware-iwlwifi-ma-b0-gf4-a0-pnvm-source",
    "linux-firmware-mt76-mt7921-wm-source",
    "linux-firmware-mt76-mt7921-rom-patch-source",
    "linux-firmware-mt76-mt7922-wm-source",
    "linux-firmware-mt76-mt7922-rom-patch-source",
    "linux-firmware-mt76-mt7925-wm-source",
    "linux-firmware-mt76-mt7925-rom-patch-source",
    "linux-firmware-mt76-mt7920-wm-source",
    "linux-firmware-mt76-mt7920-rom-patch-source",
    "linux-firmware-mt76-mt7902-wm-source",
    "linux-firmware-mt76-mt7902-rom-patch-source",
    "linux-firmware-rtw88-rtw8822c-source",
    "linux-firmware-rtw88-rtw8822c-wow-source",
    "linux-firmware-rtw88-rtw8821c-source",
    "linux-firmware-rtw88-rtw8822b-source",
    "linux-firmware-rtw89-rtw8852a-source",
    "linux-firmware-rtw89-rtw8852b-source",
    "linux-firmware-rtw89-rtw8852c-source",
    "linux-firmware-ath10k-qca6174-firmware-6-source",
    "linux-firmware-ath10k-qca6174-board-2-source",
    "linux-firmware-ath10k-qca6174-board-source",
    "linux-firmware-ath12k-wcn7850-amss-source",
    "linux-firmware-ath12k-wcn7850-m3-source",
    "linux-firmware-ath12k-wcn7850-board-2-source",
    "linux-firmware-amdgpu-dcn-3-5-1-dmcub-source",
    "linux-firmware-amdgpu-gc-11-5-1-imu-source",
    "linux-firmware-amdgpu-gc-11-5-1-me-source",
    "linux-firmware-amdgpu-gc-11-5-1-mec-source",
    "linux-firmware-amdgpu-gc-11-5-1-mes1-source",
    "linux-firmware-amdgpu-gc-11-5-1-mes-2-source",
    "linux-firmware-amdgpu-gc-11-5-1-pfp-source",
    "linux-firmware-amdgpu-gc-11-5-1-rlc-source",
    "linux-firmware-amdgpu-psp-14-0-1-ta-source",
    "linux-firmware-amdgpu-psp-14-0-1-toc-source",
    "linux-firmware-amdgpu-sdma-6-1-1-source",
    "linux-firmware-amdgpu-vcn-4-0-6-source",
    "linux-firmware-amdgpu-vcn-4-0-6-1-source",
    "linux-firmware-amdgpu-vpe-6-1-1-source",
    "linux-firmware-amdgpu-gc-11-0-1-mes-2-source",
    "linux-firmware-amdgpu-gc-11-0-1-mes1-source",
    "linux-firmware-amdgpu-gc-11-0-1-imu-source",
    "linux-firmware-amdgpu-dcn-3-1-4-dmcub-source",
    "linux-firmware-amdgpu-gc-11-0-1-me-source",
    "linux-firmware-amdgpu-gc-11-0-1-mec-source",
    "linux-firmware-amdgpu-gc-11-0-1-pfp-source",
    "linux-firmware-amdgpu-gc-11-0-1-rlc-source",
    "linux-firmware-amdgpu-green-sardine-asd-source",
    "linux-firmware-amdgpu-green-sardine-ce-source",
    "linux-firmware-amdgpu-green-sardine-dmcub-source",
    "linux-firmware-amdgpu-green-sardine-me-source",
    "linux-firmware-amdgpu-green-sardine-mec-source",
    "linux-firmware-amdgpu-green-sardine-pfp-source",
    "linux-firmware-amdgpu-green-sardine-rlc-source",
    "linux-firmware-amdgpu-green-sardine-sdma-source",
    "linux-firmware-amdgpu-green-sardine-ta-source",
    "linux-firmware-amdgpu-green-sardine-vcn-source",
    "linux-firmware-amdgpu-psp-13-0-4-ta-source",
    "linux-firmware-amdgpu-psp-13-0-4-toc-source",
    "linux-firmware-amdgpu-sdma-6-0-1-source",
    "linux-firmware-amdgpu-vcn-4-0-2-source",
    "linux-firmware-ath11k-wcn6855-amss-source",
    "linux-firmware-ath11k-wcn6855-board-2-source",
    "linux-firmware-ath11k-wcn6855-m3-source",
    "linux-firmware-ath11k-wcn6855-regdb-source",
];

pub fn all() -> Vec<SourcePin> {
    all_with(FOREIGN)
}

pub fn by_key(key: &str) -> Option<SourcePin> {
    by_key_with(key, FOREIGN)
}

/// Every NAME a marked pin (applications/packages.md#the-sandboxed-application-marker)
/// answers to — its key AND its aliases.
///
/// A set built from keys alone is a hole rather than an approximation, and
/// review is what found it: `by_key` RESOLVES an alias, so a recipe naming a
/// marked pin by one gets the payload's bytes with the mark intact, while a
/// key-only set answers "not marked" for that same name. The tool-channel
/// refusal and the closure query both ask that set, so the pin would be neither
/// refused nor reported. Two shipped pin names are aliases today, so this is
/// reachable rather than hypothetical.
pub fn foreign_names() -> Vec<String> {
    foreign_names_with(FOREIGN)
}

fn all_with(foreign: &[&str]) -> Vec<SourcePin> {
    PINS.iter()
        .map(|pin| materialize_with(pin, pin.key, foreign))
        .collect()
}

fn foreign_names_with(foreign: &[&str]) -> Vec<String> {
    PINS.iter()
        .filter(|pin| foreign.contains(&pin.key))
        .flat_map(|pin| std::iter::once(pin.key).chain(pin.aliases.iter().copied()))
        .map(str::to_string)
        .collect()
}

fn by_key_with(key: &str, foreign: &[&str]) -> Option<SourcePin> {
    PINS.iter()
        .find(|pin| pin.key == key || pin.aliases.iter().any(|alias| *alias == key))
        .map(|pin| materialize_with(pin, key, foreign))
}

/// Every function above takes its roster as an ARGUMENT, and the public entry
/// points exist only to supply `FOREIGN`. The behavior remains tested through the
/// `_with` pair over fixtures so misspellings, aliases and an empty roster stay
/// observable independently of the reviewed production entry. The wiring is
/// pinned in source by
/// `the_public_pair_is_the_only_place_the_real_roster_is_read`.
fn materialize_with(pin: &PinDef, key: &str, foreign: &[&str]) -> SourcePin {
    let out = SourcePin::new(key, pin.url, pin.sha256, pin.file);
    // Keyed on the PIN's own key, never on `key` — which may be an ALIAS, and a
    // pin that is foreign under one name and ordinary under another is the same
    // bytes admitted twice under two different trust answers.
    if foreign.contains(&pin.key) {
        out.mark_foreign()
    } else {
        out
    }
}

/// The Debian build root's lock (TRUST.md, "Debian build root"): an image layer and the
/// .debs unpacked over it, resolved by `td-feed debian-root resolve`. These
/// pins are a class of their own: `by_key` and `all` never return one, so no
/// recipe input or seed can name it, and `source-pins` omits them, so no
/// consumer of that list meets one. `td-feed warm build-root` caches them.
const BUILD_ROOT_LOCK: &str = include_str!("debian-root.lock");

pub fn build_root_pins() -> Result<Vec<SourcePin>, String> {
    Ok(td_engine::debian_root::parse(BUILD_ROOT_LOCK)?
        .pins
        .iter()
        .map(|pin| SourcePin::new(&pin.key, &pin.url, &pin.sha256, &pin.file))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test peers' pins (TRUST.md, "Debian test peers") are ordinary ones, which
    /// the test that runs a peer can name, unlike the build root's. The lock is
    /// what `td-feed debian-root resolve` found, over the layer that root has.
    #[test]
    fn the_test_peers_lock_is_the_table_and_over_the_build_root() {
        let lock = include_str!("test-peers.lock");
        let rows: Vec<Vec<&str>> = lock
            .lines()
            .filter_map(|line| line.strip_prefix("deb "))
            .map(|row| row.split_whitespace().collect())
            .collect();
        let resolved: Vec<[&str; 4]> = rows
            .iter()
            .map(|row| [row[0], row[1], row[2], row[4]])
            .collect();
        let pins = all();
        let pinned: Vec<[&str; 4]> = pins
            .iter()
            .filter(|pin| pin.key.starts_with("test-peer-"))
            .map(|pin| [&pin.key[..], &pin.file, &pin.sha256, &pin.url])
            .collect();
        assert!(!resolved.is_empty());
        assert_eq!(pinned, resolved);
        // As a watch spells it: without Debian's epoch.
        let resolved = rows
            .iter()
            .map(|row| (row[0], row[5].split(':').next_back()));
        let pinned = versions().into_iter();
        let pinned = pinned.filter(|(key, _)| key.starts_with("test-peer-"));
        assert!(pinned
            .map(|(key, version)| (key, Some(version)))
            .eq(resolved));
        let layer = &build_root_pins().unwrap()[0];
        let over = format!("\nover debian-root.lock {}\n", layer.sha256);
        assert!(lock.contains(&over), "resolve the peers again");
        // OpenSSL's command loads the root's libssl, so it is never older.
        let snapshot = |lock: &'static str| {
            let mut named = lock.lines().filter_map(|l| l.strip_prefix("snapshot "));
            named.next().filter(|when| when.len() == 16)
        };
        let root = snapshot(include_str!("debian-root.lock"));
        assert!(root.is_some() && snapshot(lock) >= root);
    }

    #[test]
    fn the_build_root_lock_pins_a_layer_and_its_debs() {
        let pins = build_root_pins().unwrap();
        assert!(pins.len() > 1, "a layer and at least one .deb");
        assert!(pins.iter().all(|pin| pin.key.starts_with("debian-root-")));
        assert!(pins.iter().all(|pin| !pin.foreign()));
        let layer = pins
            .iter()
            .find(|pin| pin.key == "debian-root-layer")
            .unwrap();
        assert!(layer.url.starts_with("https://registry-1.docker.io/v2/"));
    }

    /// The build root's pins must be unreachable by every name an ordinary
    /// recipe input resolves through, and share no cache file with a seed pin.
    #[test]
    fn build_root_pins_are_unreachable_by_name_and_disjoint_from_seed_pins() {
        let seeds = all();
        for pin in build_root_pins().unwrap() {
            assert!(by_key(&pin.key).is_none(), "{} resolves by key", pin.key);
            assert!(
                seeds
                    .iter()
                    .all(|seed| seed.key != pin.key && seed.file != pin.file),
                "{} collides with a seed pin",
                pin.key
            );
        }
        assert!(PINS.iter().all(|pin| !pin.key.starts_with("debian-root-")
            && !pin.aliases.iter().any(|a| a.starts_with("debian-root-"))));
    }

    #[test]
    fn catalog_carries_all_legacy_source_locks() {
        assert_eq!(all().len(), 155);
    }

    /// A roster keyed by NAME can name nothing, and this workstream has twice
    /// refused that shape: a declaration reaching no path reads as enforcement
    /// and is none. Here it would be worse than a no-op — a misspelt entry
    /// leaves the payload it meant to mark UNMARKED, which is the answer every
    /// check downstream then gives.
    ///
    /// A KEY and never an alias, because `materialize` marks on `pin.key`: an
    /// alias listed here would resolve to a pin that is foreign under one name
    /// and ordinary under another.
    fn unresolved(foreign: &[&str], pins: &[PinDef]) -> Vec<String> {
        foreign
            .iter()
            .filter(|name| !pins.iter().any(|pin| pin.key == **name))
            .map(|name| (*name).to_string())
            .collect()
    }

    /// Device firmware is a pin key from linux-firmware's reviewed tag,
    /// never an alias and never marked: no recipe executes it, and the mark
    /// would refuse the kernel's ordinary input channel.
    #[test]
    fn device_firmware_names_unmarked_pins_from_the_reviewed_tag() {
        assert!(unresolved(DEVICE_FIRMWARE, PINS).is_empty());
        for key in DEVICE_FIRMWARE {
            let pin = by_key(key).unwrap_or_else(|| unreachable!("{key}"));
            assert!(!pin.foreign(), "{key} is marked");
            assert!(
                pin.url.starts_with(
                    "https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/"
                ),
                "{key}"
            );
            assert!(PINS.iter().all(|def| !def.aliases.contains(key)));
        }
    }

    #[test]
    fn cpu_microcode_is_unmarked_and_not_device_firmware() {
        assert!(unresolved(CPU_MICROCODE, PINS).is_empty());
        for key in CPU_MICROCODE {
            let pin = by_key(key).unwrap_or_else(|| unreachable!("{key}"));
            assert!(!pin.foreign(), "{key} is marked");
            assert!(!DEVICE_FIRMWARE.contains(key), "{key}");
        }
    }

    #[test]
    fn every_foreign_name_is_a_pin_key() {
        // This fixture keeps the misspelling and alias cases observable without
        // depending on whichever reviewed pins the real roster currently names.
        let pins = [PinDef {
            key: "app",
            aliases: &["app-alias"],
            url: "u",
            sha256: "s",
            file: "f",
            version: "1",
        }];
        assert!(unresolved(&["app"], &pins).is_empty());
        assert_eq!(unresolved(&["typo"], &pins), vec!["typo".to_string()]);
        assert_eq!(
            unresolved(&["app-alias"], &pins),
            vec!["app-alias".to_string()],
            "an alias must not satisfy the check — materialize marks on the key"
        );
        assert!(
            unresolved(FOREIGN, PINS).is_empty(),
            "a FOREIGN name that resolves to no pin marks nothing, and every \
             check downstream then answers `not foreign'"
        );
        // The count is the reviewable artifact, so it is asserted rather than
        // left to be read. Adding an application changes this number.
        assert_eq!(
            FOREIGN.len(),
            1,
            "only ripgrep remains a pinned foreign payload"
        );
    }

    /// The mark is a property of the PIN, so it must answer the same however the
    /// pin was asked for — and an ALIAS in the roster must mark nothing, which is
    /// what makes the key-only rule above load-bearing rather than a convention.
    #[test]
    fn the_mark_rides_the_pin_not_the_name_it_was_asked_for() {
        let pin = PinDef {
            key: "app",
            aliases: &["app-alias"],
            url: "u",
            sha256: "s",
            file: "f",
            version: "1",
        };
        assert!(materialize_with(&pin, "app", &["app"]).foreign());
        assert!(
            materialize_with(&pin, "app-alias", &["app"]).foreign(),
            "asking by alias must not lose the mark"
        );
        assert!(!materialize_with(&pin, "app", &["other"]).foreign());
        assert!(
            !materialize_with(&pin, "app", &["app-alias"]).foreign(),
            "an alias in the roster marks nothing — hence the key-only check"
        );
        let marked: Vec<String> = all()
            .into_iter()
            .filter(|pin| pin.foreign())
            .map(|pin| pin.key)
            .collect();
        assert_eq!(marked, vec!["ripgrep-seed-source".to_string()]);
    }

    /// The PRODUCTION lookup, over a REAL pin key, which is the route every
    /// shipped recipe takes: no catalog recipe calls `source_pin` directly, so
    /// the fixture-`PinDef` test above and the shipped code met nowhere until
    /// this one. Driven through `by_key_with` so the fixture can mark an ordinary
    /// production pin without changing the reviewed roster.
    #[test]
    fn the_production_lookup_marks_a_real_pin_from_the_roster() {
        let key = "zlib-x86-64-source";
        assert!(!by_key(key).unwrap().foreign(), "ordinary as shipped");
        assert!(by_key_with(key, &[key]).unwrap().foreign());
        assert_eq!(
            all_with(&[key])
                .iter()
                .filter(|pin| pin.foreign())
                .map(|pin| pin.key.clone())
                .collect::<Vec<_>>(),
            vec![key.to_string()],
            "exactly the named pin, and no neighbour"
        );
    }

    /// Pin the one production read of the reviewed roster. Value tests prove
    /// the current seed is marked; this source assertion also refuses a second
    /// bypassing materializer or an alternate roster read.
    #[test]
    fn the_public_pair_is_the_only_place_the_real_roster_is_read() {
        let src = include_str!("source_pins.rs");
        let shipped = match src.find("\n#[cfg(test)]\nmod tests {") {
            Some(at) => src.get(..at).unwrap_or(src),
            None => src,
        };
        let reads: Vec<&str> = shipped
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("FOREIGN") && !l.starts_with("///") && !l.starts_with("//"))
            .collect();
        assert_eq!(
            reads,
            vec![
                "const FOREIGN: &[&str] = &[\"ripgrep-seed-source\"];",
                "all_with(FOREIGN)",
                "by_key_with(key, FOREIGN)",
                "foreign_names_with(FOREIGN)",
            ],
            "the roster is declared once and read by exactly the three public \
             entry points — a fourth reader, or any of these passing something \
             else, is how a marked pin comes back unmarked"
        );
    }

    #[test]
    fn foreign_names_include_only_declared_pins() {
        // A pin with no alias contributes exactly its key, and a neighbour's
        // names are not swept in with it.
        assert_eq!(
            foreign_names_with(&["zlib-x86-64-source"]),
            vec!["zlib-x86-64-source".to_string()]
        );
        assert!(foreign_names_with(&[]).is_empty());
        // A name that resolves to no pin contributes nothing, which is what
        // `every_foreign_name_is_a_pin_key` refuses at the roster instead.
        assert!(foreign_names_with(&["linux-headers"]).is_empty());
    }

    /// The forge's worker reads the table as text, from a commit it does
    /// not run (`td-forge/src/repository/integrate/jobs/ready/pins.rs`): an
    /// entry it cannot read is a file its guests lack.
    #[test]
    fn every_pin_is_written_as_the_forge_worker_reads_it() {
        let src = include_str!("source_pins.rs");
        let (shipped, _) = src.split_once("\n#[cfg(test)]\nmod ").unwrap();
        // The type's own declaration is the one more.
        assert_eq!(shipped.matches("PinDef {").count(), PINS.len() + 1);
        for pin in PINS {
            let fields = format!(
                "        url: \"{}\",\n        sha256: \"{}\",\n        file: \"{}\",\n",
                pin.url, pin.sha256, pin.file
            );
            assert!(shipped.contains(&fields), "{}", pin.key);
        }
    }
}
