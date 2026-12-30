#!/usr/bin/env python3
"""Verify the flash artifacts produced by the Nano Buildroot job."""

import hashlib
import json
import lzma
import struct
import sys
from pathlib import Path


def aligned(value):
    return (value + 3) & ~3


def fdt(data):
    magic, length, pos, strings, _, _, _, _, _, size = struct.unpack_from('>10I', data)
    assert magic == 0xd00dfeed and length == len(data)
    end = pos + size
    path = []
    properties = {}
    while pos < end:
        token, = struct.unpack_from('>I', data, pos)
        pos += 4
        if token == 1:
            stop = data.index(b'\0', pos)
            path.append(data[pos:stop].decode())
            pos = aligned(stop + 1)
        elif token == 2:
            path.pop()
        elif token == 3:
            length, offset = struct.unpack_from('>II', data, pos)
            pos += 8
            start = strings + offset
            name = data[start:data.index(b'\0', start)].decode()
            properties['/'.join(path) or '/', name] = data[pos:pos + length]
            pos = aligned(pos + length)
        elif token == 9:
            return properties
        elif token != 4:
            raise ValueError(f'Unknown FDT token {token}')
    raise ValueError('Missing FDT end token')


def frm(path, partition_size):
    data = path.read_bytes()
    body, checksum = data[:-33], data[-33:]
    assert len(data) <= partition_size, (len(data), partition_size)
    assert checksum == hashlib.md5(body).hexdigest().encode() + b'\n', path
    print(f'{path.name}: {len(data)} bytes, SHA256 {hashlib.sha256(data).hexdigest()}')
    return body


def rootfs_files(raw):
    result = {}
    pos = 0
    while pos + 110 <= len(raw):
        assert raw[pos:pos + 6] == b'070701'
        values = [int(raw[i:i + 8], 16) for i in range(pos + 6, pos + 110, 8)]
        start = pos + 110
        name = raw[start:start + values[11] - 1].decode().removeprefix('./')
        pos = aligned(start + values[11])
        if name == 'TRAILER!!!':
            return result
        if name.startswith(('usr/libexec/zefir/', 'etc/init.d/S60')) or name in (
            'etc/init.d/S20zefir-radio',
            'usr/bin/maia-delivery', 'usr/sbin/goofy_lease.sh', 'usr/lib/goofy/video-ready.sh', 'opt/vfat.img',
            'root/info.html', 'root/index.html', 'etc/motd.plain',
        ):
            result[name] = (values[1], raw[pos:pos + values[6]])
        pos = aligned(pos + values[6])
    raise ValueError('Missing CPIO trailer')


def verify_label(image):
    start = 512 * struct.unpack_from('<I', image, 454)[0]
    sector = struct.unpack_from('<H', image, start + 11)[0]
    reserved = struct.unpack_from('<H', image, start + 14)[0]
    fat_size = struct.unpack_from('<H', image, start + 22)[0]
    root_size = 32 * struct.unpack_from('<H', image, start + 17)[0]
    root = start + (reserved + image[start + 16] * fat_size) * sector
    expected = b'ZEFIR      '
    assert image[start + 43:start + 54] == expected
    labels = [image[i:i + 11] for i in range(root, root + root_size, 32)
              if image[i + 11] == 8 and image[i] != 0xe5]
    assert labels == [expected], labels


def main(images, agent, expected_seed=""):
    data = frm(images / 'pluto.frm', 0x1e00000)
    tree = fdt(data)
    for node in ('fpga@1', 'linux_kernel@1', 'ramdisk@1'):
        assert tree[f'/images/{node}/hash@1', 'value'] == hashlib.md5(
            tree[f'/images/{node}', 'data']).digest()
    assert tree['/', 'magic'] == b'ITB PlutoSDR (ADALM-PLUTO)\0'
    for (node, name), value in tree.items():
        if node.startswith('/configurations/config@') and name == 'fpga':
            assert value == b'fpga@1\0'
    assert hashlib.sha256(tree['/images/fpga@1', 'data']).hexdigest() == (
        'b410d1eb9942dedc56f95a7ee39b37f9a11e9014839178415d4d118e25d45543')
    dt = fdt(tree['/images/fdt@1', 'data'])
    assert dt['/memory', 'reg'] == bytes.fromhex('0000000020000000')
    phy, = [node for node, prop in dt
            if node.endswith('/ad9361-phy@0') and prop == 'compatible']
    assert dt[phy, 'compatible'] == b'zefir,ad9361-obs006d\0'
    assert struct.unpack('>6I', dt[phy, 'adi,rx-path-clock-frequencies']) == (
        983040000, 491520000, 245760000, 122880000, 61440000, 61440000)
    assert struct.unpack('>6I', dt[phy, 'adi,tx-path-clock-frequencies']) == (
        983040000, 245760000, 122880000, 61440000, 61440000, 61440000)
    assert dt[phy, 'adi,rf-rx-bandwidth-hz'] == struct.pack('>I', 56000000)
    partitions = {node.split('@')[-1]: struct.unpack('>II', value)
                  for (node, name), value in dt.items()
                  if '/partition@qspi-' in node and name == 'reg'}
    assert partitions == {
        'qspi-fsbl-uboot': (0, 0x100000),
        'qspi-uboot-env': (0x100000, 0x20000),
        'qspi-nvmfs': (0x120000, 0xe0000),
        'qspi-linux': (0x200000, 0x1e00000),
    }

    files = rootfs_files(lzma.decompress(tree['/images/ramdisk@1', 'data']))
    for path, built in (
        ('usr/bin/maia-delivery', 'maia-httpd'),
        ('usr/libexec/zefir/obs-ffm1-iio', 'obs-ffm1-iio'),
    ):
        mode, file_data = files[path]
        assert mode & 0o111 and file_data == (agent / built).read_bytes(), path
    overlay = Path(__file__).resolve().parents[1] / 'board/tezuka/nano/overlay_goofy'
    for path in ('usr/sbin/goofy_lease.sh', 'usr/lib/goofy/video-ready.sh'):
        assert files[path][1] == (overlay / path).read_bytes(), path
    assert files['usr/sbin/goofy_lease.sh'][0] & 0o111
    for path in ('obs_dma.ko', 'obs_ad9361.ko', 'xilinx-xadc.ko', 'obs-fl-ctl'):
        assert files['usr/libexec/zefir/' + path][1].startswith(b'\x7fELF')
    dma = 'usr/libexec/zefir/obs_dma.ko'
    assert files[dma][1] == (overlay / dma).read_bytes() and b'obs_prd1' in files[dma][1]
    assert b'/api/system/products' in files['usr/bin/maia-delivery'][1]
    assert b'alias=spi:ad9361-obs006d\0' in files['usr/libexec/zefir/obs_ad9361.ko'][1]
    owner = json.loads(files['usr/libexec/zefir/owner.json'][1])
    assert owner['fastlock_defaults']['path'] == '/mnt/jffs2/zefir/fastlock-defaults.json'
    assert owner['fastlock_defaults']['factory_seed_path'] == '/usr/libexec/zefir/fastlock-seed.json'
    assert owner['fastlock_defaults']['temperature_warning_milli_c'] == 10000
    seed = 'usr/libexec/zefir/fastlock-seed'
    assert (seed + '.json' in files) == (seed + '.sha256' in files)
    assert not expected_seed or seed + '.json' in files, 'expected Nano factory calibration is missing'
    if seed + '.json' in files:
        seed_data = files[seed + '.json'][1]
        seed_digest = hashlib.sha256(seed_data).hexdigest()
        assert files[seed + '.sha256'][1] == (
            seed_digest.encode() + b'  fastlock-seed.json\n')
        assert not expected_seed or seed_digest == expected_seed, 'incorrect factory bank embedded in Nano image'
        print(f'Verified factory fastlock seed SHA-256 {seed_digest}')
    init = files['etc/init.d/S60maia-httpd'][1]
    early_mode, early_init = files['etc/init.d/S20zefir-radio']
    assert early_mode & 0o111 and b'S60maia-httpd setup-radio' in early_init
    prepare = files['usr/libexec/zefir/prepare-r3.sh'][1]
    assert b'bench_split544: false' in init
    assert init.index(b'sh ./prepare-r3.sh --pl-only') < init.index(b'devmem 0x7c460050')
    assert init.index(b'sh ./guard-rebind.sh --first-probe') < init.index(b'insmod ./xilinx-xadc.ko')
    assert init.index(b'require_radio_attr in_voltage_sampling_frequency 61440000') < init.index(
        b'printf \'%s\\n\' OBS_READY')
    assert prepare.index(b'devmem 0x7c460008 32 0') < prepare.index(b'devmem 0x7c460050')
    assert b'ready_dir=/tmp/pl-uart-obs-session' in init
    readiness = init.index(b'printf \'%s\\n\' OBS_READY')
    assert init.index(b'test -c /dev/obs_fl_guard') < readiness
    assert readiness < init.index(b'mv "$phase" "$ready_dir/phase"') < init.index(b'exec /usr/bin/maia-delivery')
    assert b'video_packing: true' in init
    assert b'field_video: ($host + ":18009")' in init
    verify_label(files['opt/vfat.img'][1])
    assert b'<title>ZEFIR' in files['root/info.html'][1]
    assert b'<title>ZEFIR Dashboard</title>' in files['root/index.html'][1]
    assert b'ZEFIR firmware #BUILD#' in files['etc/motd.plain'][1]

    boot = frm(images / 'boot.frm', 0x100000 + 0x20000 + 1024 + 33)
    assert len(boot[:-0x20000 - 1024]) <= 0x100000
    assert boot[:-0x20000 - 1024] == (images / 'boot.dfu').read_bytes()[:-16]
    env = boot[-0x20000 - 1024 + 4:-1024].split(b'\0\0', 1)[0].split(b'\0')
    for device in (b'stdin', b'stdout', b'stderr'):
        assert [entry for entry in env if entry.startswith(device + b'=')] == [
            device + b'=serial@e0001000']
    print('Verified Nano FIT, PRD1 HP0 TSK1 RFV1 FIELD bitstream, ARM runtime, ZEFIR branding and QSPI layout.')


if __name__ == '__main__':
    main(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3] if len(sys.argv) > 3 else "")
