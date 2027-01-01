mod helpers;

use aemu_bootimg::bootconfig::{
    MinimalAndroidConfig, bootconfig_checksum, minimal_android, parse_bootconfig,
    parse_bootconfig_checked, render_bootconfig,
};
use aemu_bootimg::{
    BootImage, BootImgError, gzip_compress, gzip_decompress, is_gzip, merge_initrd,
};
use helpers::*;
use std::collections::BTreeMap;

#[test]
fn boot_v2_round_trip() {
    let spec = BootSpec {
        version: 2,
        page_size: 2048,
        kernel: vec![0xAA; 5000],
        ramdisk: vec![0xBB; 300],
        cmdline: "console=ttyS0".into(),
        extra_cmdline: "panic=-1".into(),
        ..Default::default()
    };
    let img = build_boot_v2(&spec);
    let parsed = BootImage::parse(&img).unwrap();
    assert_eq!(parsed.header_version, 2);
    assert_eq!(parsed.page_size, 2048);
    assert_eq!(parsed.kernel, spec.kernel);
    assert_eq!(parsed.ramdisk.as_deref(), Some(spec.ramdisk.as_slice()));
    assert_eq!(parsed.cmdline, "console=ttyS0 panic=-1");
    assert_eq!(parsed.bootconfig, None);
    assert_eq!(parsed.signature_size, 0);
}

#[test]
fn boot_v3_round_trip() {
    let spec = BootSpec {
        version: 3,
        page_size: 4096,
        kernel: vec![0x11; 9000],
        ramdisk: vec![0x22; 10],
        cmdline: "console=ttyS0,115200 bootconfig".into(),
        ..Default::default()
    };
    let img = build_boot_v34(&spec);
    let parsed = BootImage::parse(&img).unwrap();
    assert_eq!(parsed.header_version, 3);
    assert_eq!(parsed.page_size, 4096);
    assert_eq!(parsed.kernel, spec.kernel);
    assert_eq!(parsed.ramdisk.as_deref(), Some(spec.ramdisk.as_slice()));
    assert_eq!(parsed.cmdline, "console=ttyS0,115200 bootconfig");
    assert_eq!(parsed.bootconfig, None);
}

#[test]
fn boot_v4_round_trip_with_signature_and_bootconfig_tail() {
    let mut bc = BTreeMap::new();
    bc.insert("androidboot.serialconsole".to_string(), "1".to_string());
    let bc_bytes = render_bootconfig(&bc);
    let spec = BootSpec {
        version: 4,
        page_size: 4096,
        kernel: vec![0x33; 4096],
        ramdisk: vec![0x44; 5000],
        cmdline: "console=ttyS0".into(),
        signature_size: 4096,
        bootconfig_tail: Some(bc_bytes.clone()),
        ..Default::default()
    };
    let img = build_boot_v34(&spec);
    let parsed = BootImage::parse(&img).unwrap();
    assert_eq!(parsed.header_version, 4);
    assert_eq!(parsed.signature_size, 4096);
    assert_eq!(parsed.kernel, spec.kernel);
    assert_eq!(parsed.ramdisk.as_deref(), Some(spec.ramdisk.as_slice()));
    assert_eq!(parsed.bootconfig.as_deref(), Some(bc_bytes.as_slice()));
    assert_eq!(parsed.cmdline, "console=ttyS0");
    let parsed_bc = parse_bootconfig_checked(parsed.bootconfig.as_ref().unwrap()).unwrap();
    assert_eq!(parsed_bc, bc);
}

#[test]
fn boot_v4_without_signature_or_tail() {
    let spec = BootSpec {
        version: 4,
        page_size: 4096,
        kernel: vec![1; 100],
        ramdisk: vec![],
        cmdline: String::new(),
        ..Default::default()
    };
    let img = build_boot_v34(&spec);
    let parsed = BootImage::parse(&img).unwrap();
    assert_eq!(parsed.signature_size, 0);
    assert_eq!(parsed.ramdisk, None);
    assert_eq!(parsed.bootconfig, None);
    assert_eq!(parsed.kernel, spec.kernel);
}

#[test]
fn vendor_boot_v3_round_trip() {
    let spec = VendorSpec {
        version: 3,
        page_size: 4096,
        cmdline: "androidboot.hardware=cutf_cvm".into(),
        vendor_ramdisk: vec![0x77; 3000],
        dtb: vec![0xD0; 200],
        bootconfig: None,
    };
    let img = build_vendor_boot(&spec);
    let parsed = aemu_bootimg::VendorBoot::parse(&img).unwrap();
    assert_eq!(parsed.header_version, 3);
    assert_eq!(parsed.page_size, 4096);
    assert_eq!(parsed.vendor_ramdisk, spec.vendor_ramdisk);
    assert_eq!(parsed.dtb.as_deref(), Some(spec.dtb.as_slice()));
    assert_eq!(parsed.vendor_bootconfig, None);
    assert_eq!(parsed.cmdline, spec.cmdline);
}

#[test]
fn vendor_boot_v4_round_trip_with_bootconfig() {
    let bc = render_bootconfig(&minimal_android(MinimalAndroidConfig::default()));
    let spec = VendorSpec {
        version: 4,
        page_size: 4096,
        cmdline: "console=ttyS0".into(),
        vendor_ramdisk: vec![0x88; 7000],
        dtb: vec![0xD1; 64],
        bootconfig: Some(bc.clone()),
    };
    let img = build_vendor_boot(&spec);
    let parsed = aemu_bootimg::VendorBoot::parse(&img).unwrap();
    assert_eq!(parsed.header_version, 4);
    assert_eq!(parsed.vendor_ramdisk, spec.vendor_ramdisk);
    assert_eq!(parsed.dtb.as_deref(), Some(spec.dtb.as_slice()));
    assert_eq!(parsed.vendor_bootconfig.as_deref(), Some(bc.as_slice()));
    let parsed_bc = parse_bootconfig_checked(parsed.vendor_bootconfig.as_ref().unwrap()).unwrap();
    assert_eq!(
        parsed_bc.get("androidboot.hardware").map(String::as_str),
        Some("cutf_cvm")
    );
}

#[test]
fn vendor_boot_v4_non_default_page_size() {
    let spec = VendorSpec {
        version: 4,
        page_size: 2048,
        cmdline: String::new(),
        vendor_ramdisk: vec![9; 100],
        dtb: vec![8; 100],
        bootconfig: Some(b"androidboot.console = ttyS0\n".to_vec()),
    };
    let img = build_vendor_boot(&spec);
    let parsed = aemu_bootimg::VendorBoot::parse(&img).unwrap();
    assert_eq!(parsed.page_size, 2048);
    assert_eq!(parsed.vendor_ramdisk, spec.vendor_ramdisk);
    assert_eq!(
        parsed.vendor_bootconfig.as_deref(),
        Some(&b"androidboot.console = ttyS0\n"[..])
    );
}

#[test]
fn errors_bad_magic_truncated_version() {
    let mut img = build_boot_v34(&BootSpec {
        version: 3,
        page_size: 4096,
        kernel: vec![1; 10],
        ..Default::default()
    });
    img[0] = b'X';
    assert!(matches!(
        BootImage::parse(&img),
        Err(BootImgError::BadMagic { .. })
    ));
    let mut v = build_boot_v34(&BootSpec {
        version: 3,
        page_size: 4096,
        kernel: vec![1; 10],
        ..Default::default()
    });
    v[0x28..0x2c].copy_from_slice(&9u32.to_le_bytes());
    assert!(matches!(
        BootImage::parse(&v),
        Err(BootImgError::UnsupportedVersion { version: 9 })
    ));
    assert!(matches!(
        BootImage::parse(&[0u8; 10]),
        Err(BootImgError::Truncated { .. })
    ));
    let mut small = img.clone();
    small.truncate(20);
    assert!(matches!(
        BootImage::parse(&small),
        Err(BootImgError::Truncated { .. })
    ));
    let bad_page = {
        let mut b = build_boot_v2(&BootSpec {
            version: 2,
            page_size: 2048,
            kernel: vec![1; 8],
            ..Default::default()
        });
        b[0x24..0x28].copy_from_slice(&0u32.to_le_bytes());
        b[0..8].copy_from_slice(b"ANDROID!");
        b[0x28..0x2c].copy_from_slice(&2u32.to_le_bytes());
        b
    };
    assert!(matches!(
        BootImage::parse(&bad_page),
        Err(BootImgError::InvalidPageSize(0))
    ));
    assert!(matches!(
        aemu_bootimg::VendorBoot::parse(b"NOTVNDR!"),
        Err(BootImgError::BadMagic { .. })
    ));
}

#[test]
fn truncated_section_out_of_bounds() {
    let spec = BootSpec {
        version: 3,
        page_size: 4096,
        kernel: vec![1; 100],
        ramdisk: vec![2; 100],
        ..Default::default()
    };
    let mut img = build_boot_v34(&spec);
    img.truncate(4096 + 50);
    assert!(matches!(
        BootImage::parse(&img),
        Err(BootImgError::OutOfBounds { name: "kernel", .. })
    ));
}

#[test]
fn gzip_round_trip_and_magic() {
    let data = b"hello ramdisk payload, repeated repeated repeated".repeat(50);
    let gz = gzip_compress(&data).unwrap();
    assert!(is_gzip(&gz));
    assert!(!is_gzip(&data));
    assert!(!is_gzip(&[0x1f]));
    assert_eq!(gzip_decompress(&gz).unwrap(), data);
    assert!(gzip_decompress(&[0x1f, 0x8b, 0, 0]).is_err());
}

#[test]
fn newc_concat_merge_raw() {
    let base = newc_archive("init", b"#!/bin/sh\n");
    let vendor = newc_archive("fstab.aemu", b"system / ext4 ro\n");
    let merged = merge_initrd(&base, &vendor).unwrap();
    assert_eq!(merged.len(), base.len() + vendor.len());
    assert_eq!(&merged[..base.len()], base.as_slice());
    assert_eq!(&merged[base.len()..], vendor.as_slice());
    assert_eq!(merged.len() % 4, 0);
}

#[test]
fn newc_concat_merge_gzip_mixed_and_base_first() {
    let base = newc_archive("init", b"first archive payload");
    let vendor = newc_archive("vendor.rc", b"vendor init script");
    let base_gz = gzip_compress(&base).unwrap();
    let merged = merge_initrd(&base_gz, &vendor).unwrap();
    assert!(merged.starts_with(b"070701"));
    assert!(merged.windows(10).any(|w| w == b"TRAILER!!!"));
    assert_eq!(&merged[..base.len()], base.as_slice());
    assert_eq!(&merged[base.len()..], vendor.as_slice());
    let vendor_gz = gzip_compress(&vendor).unwrap();
    let merged2 = merge_initrd(&base, &vendor_gz).unwrap();
    assert_eq!(merged2, merged);
    // padding when base is not 4-byte aligned
    let mut unaligned = base.clone();
    unaligned.push(b'x');
    let merged3 = merge_initrd(&unaligned, &vendor).unwrap();
    assert_eq!(merged3.len(), align_up(unaligned.len(), 4) + vendor.len());
    assert_eq!(merged3[unaligned.len()..unaligned.len() + 3], [0, 0, 0]);
}

#[test]
fn bootconfig_parse_render_round_trip_and_footer() {
    let mut map = BTreeMap::new();
    map.insert("androidboot.hardware".into(), "cutf_cvm".into());
    map.insert("androidboot.serialconsole".into(), "1".into());
    map.insert("androidboot.console".into(), "ttyS0".into());
    map.insert("custom.quoted".into(), "a b".into());
    map.insert("custom.bare".into(), String::new());
    let rendered = render_bootconfig(&map);
    assert!(rendered.ends_with(b"#BOOTCONFIG\n"));
    assert_eq!(rendered.len() % 4, 0);
    let magic_pos = rendered.len() - 12;
    let size =
        u32::from_le_bytes(rendered[magic_pos - 8..magic_pos - 4].try_into().unwrap()) as usize;
    let csum = u32::from_le_bytes(rendered[magic_pos - 4..magic_pos].try_into().unwrap());
    assert_eq!(size % 4, 0);
    assert_eq!(
        csum,
        bootconfig_checksum(&rendered[magic_pos - 8 - size..magic_pos - 8])
    );

    assert_eq!(parse_bootconfig(&rendered), map);
    assert_eq!(parse_bootconfig_checked(&rendered).unwrap(), map);

    // corrupt checksum -> checked parse errors, unchecked still parses
    let mut bad = rendered.clone();
    let csum_pos = magic_pos - 4;
    bad[csum_pos] ^= 0xff;
    assert!(parse_bootconfig_checked(&bad).is_err());
    assert_eq!(parse_bootconfig(&bad), map);

    // plain text without footer parses too
    let plain = parse_bootconfig(b"key = value\nflag\nquoted = \"hello world\"\n# comment\n");
    assert_eq!(plain.get("key").map(String::as_str), Some("value"));
    assert_eq!(plain.get("flag").map(String::as_str), Some(""));
    assert_eq!(plain.get("quoted").map(String::as_str), Some("hello world"));
    assert!(!plain.contains_key("# comment"));
}

#[test]
fn bootconfig_footer_with_trailing_alignment_bytes() {
    let map = BTreeMap::from([("k".to_string(), "v".to_string())]);
    let mut bytes = render_bootconfig(&map);
    bytes.extend_from_slice(&[0, 0, 0]);
    assert_eq!(parse_bootconfig_checked(&bytes).unwrap(), map);
}

#[test]
fn minimal_android_keys() {
    let cfg = MinimalAndroidConfig {
        adb_tcp_port: Some(5555),
        ..Default::default()
    };
    let map = minimal_android(cfg);
    let expect = [
        ("androidboot.hardware", "cutf_cvm"),
        ("androidboot.console", "ttyS0"),
        ("androidboot.serialconsole", "1"),
        ("androidboot.hardware.gralloc", "minigbm"),
        ("androidboot.hardware.hwcomposer", "drm_hwcomposer"),
        ("androidboot.hardware.egl", "angle"),
        ("androidboot.hardware.vulkan", "lvp"),
        ("androidboot.opengles.version", "196609"),
        ("androidboot.adbd.tcp.port", "5555"),
    ];
    for (k, v) in expect {
        assert_eq!(
            map.get(k).map(String::as_str),
            Some(v),
            "missing or wrong key {k}"
        );
    }
    // survive render/parse
    let rendered = render_bootconfig(&map);
    assert_eq!(parse_bootconfig_checked(&rendered).unwrap(), map);

    let cfg2 = MinimalAndroidConfig {
        hardware: "aemu".into(),
        serialconsole: false,
        vmm: Some("aemu".into()),
        serialno: Some("AEMU123".into()),
        fstab_suffix: Some("cf.ext4".into()),
        hw_timeout_multiplier: Some(3),
        ..Default::default()
    };
    let map2 = minimal_android(cfg2);
    assert_eq!(map2["androidboot.hardware"], "aemu");
    assert_eq!(map2["androidboot.serialconsole"], "0");
    assert_eq!(map2["androidboot.hypervisor.version"], "cf-aemu");
    assert_eq!(map2["androidboot.hypervisor.vm.supported"], "1");
    assert_eq!(map2["androidboot.hypervisor.protected_vm.supported"], "0");
    assert_eq!(map2["androidboot.serialno"], "AEMU123");
    assert_eq!(map2["androidboot.fstab_suffix"], "cf.ext4");
    assert_eq!(map2["androidboot.hw_timeout_multiplier"], "3");
    assert!(!map2.contains_key("androidboot.adbd.tcp.port"));
}
