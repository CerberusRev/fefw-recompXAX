# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit tests for apply_exefs_patches() and collect_exefs_patches() in fefw_build.py.
Run: python game-build/release/exefs_gap_test.py"""
import hashlib
import os
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import fefw_build as f  # noqa: E402

BID = 'DB93B0125F4850601D61C3EDDE012F8EB2ECFE77'
OTHER_BID = 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'


def make(segs, body):
    h = bytearray(0x100)
    h[0:4] = b'NSO0'
    for i, (fo, mo, sz) in enumerate(segs):
        h[0x10 + 0x10 * i:0x14 + 0x10 * i] = fo.to_bytes(4, 'little')
        h[0x14 + 0x10 * i:0x18 + 0x10 * i] = mo.to_bytes(4, 'little')
        h[0x18 + 0x10 * i:0x1C + 0x10 * i] = sz.to_bytes(4, 'little')
        h[0x60 + 4 * i:0x64 + 4 * i] = sz.to_bytes(4, 'little')
    return bytes(h) + body


def seg(o, i):
    fo, mo, sz = (int.from_bytes(o[0x10 + 0x10 * i + k:0x14 + 0x10 * i + k], 'little') for k in (0, 4, 8))
    return fo, mo, sz


def arm_branch(src, dst, link=True):
    """4-byte little-endian AArch64 b / bl from module offset `src` to `dst`."""
    imm = ((dst - src) >> 2) & 0x03FFFFFF
    op = 0x94000000 if link else 0x14000000
    return (op | imm).to_bytes(4, 'little')


def make_ips32(records):
    out = bytearray(b'IPS32')
    for off, payload in records:
        out += off.to_bytes(4, 'big') + len(payload).to_bytes(2, 'big') + payload
    out += b'EEOF'
    return bytes(out)


def run(*files):
    """Apply one patch file per list of records (named w0, w1, ... in order) to a synthetic NSO -> the patched bytes."""
    segs = [(0x100, 0, 0xD00), (0x100 + 0xD00, 0x1000, 0x800), (0x100 + 0x1500, 0x2000, 0x400)]
    with tempfile.TemporaryDirectory() as d:
        p = os.path.join(d, 'main')
        with open(p, 'wb') as out:
            out.write(make(segs, b'T' * 0xD00 + b'R' * 0x800 + b'D' * 0x400 + b'TAIL'))
        f.apply_exefs_patches(p, [('m%d' % i, 'w%d' % i, recs) for i, recs in enumerate(files)])
        with open(p, 'rb') as patched:
            return patched.read()


def test_alignment_gaps():
    o = run([(0x10, b'\xcc')])                                   # in-segment only: nothing widens
    assert seg(o, 0) == (0x100, 0, 0xD00) and len(o) == 0x100 + 0x1900 + 4
    o = run([(0xE00, b'\xaa' * 4), (0x1FFC, b'\xbb' * 8)])       # both gaps; the second record runs on into data
    assert seg(o, 0) == (0x100, 0, 0x1000) and seg(o, 1) == (0x1100, 0x1000, 0x1000) and seg(o, 2) == (0x2100, 0x2000, 0x400)
    assert o[-4:] == b'TAIL'
    assert o[0x100 + 0xE00:0x100 + 0xE04] == b'\xaa' * 4 and o[0x100 + 0x1FFC:0x100 + 0x2004] == b'\xbb' * 8
    for i in range(3):
        fo, _, sz = seg(o, i)
        assert o[0xA0 + 0x20 * i:0xC0 + 0x20 * i] == hashlib.sha256(o[fo:fo + sz]).digest()
    try:
        run([(0x2500, b'x')])                                    # past data: still an error
        assert False
    except f.Fail:
        pass
    for gap in (0xE00, 0x1900):                                  # two files on the same gap bytes (after text, after rodata): refused
        try:
            run([(gap, b'\xaa' * 8)], [(gap + 4, b'\xbb' * 8)])
            assert False
        except f.Fail as e:
            assert 'w0 and w1' in str(e) and '0x%x' % (gap + 4) in str(e)
    run([(0xE00, b'\xaa' * 4)], [(0xE04, b'\xbb' * 4)])          # separate gap bytes: both apply
    run([(0xE00, b'\xaa' * 8), (0xE04, b'\xbb' * 4)])            # one file may rewrite its own gap bytes
    o = run([(0x10, b'\xaa')], [(0x10, b'\xbb')])                # inside a segment the later file still wins
    assert o[0x100 + 0x10] == 0xBB


def test_out_of_text_branches():
    nop = (0xD503201F).to_bytes(4, 'little')
    # Branch within original text: ok
    run([(0x100, arm_branch(0x100, 0x200, link=True))])
    run([(0x100, arm_branch(0x100, 0x200, link=False))])
    # Branch from original text into widened text alignment gap: ok
    run([(0x100, arm_branch(0x100, 0xE00, link=True)), (0xE00, nop)])
    # Branch from original text into another module (issue #345 pattern): refused
    try:
        run([(0x100, arm_branch(0x100, 0x7409828, link=True))])
        assert False
    except f.Fail as e:
        assert 'w0' in str(e) and 'main+0x100' in str(e) and 'bl main+0x7409828' in str(e), str(e)
    # Unconditional b into rodata (outside text): refused
    try:
        run([(0x100, arm_branch(0x100, 0x1200, link=False))])
        assert False
    except f.Fail as e:
        assert 'b main+0x1200' in str(e), str(e)
    # Backward branch before start of text: refused
    try:
        run([(0x10, arm_branch(0x10, -0x10, link=True))])
        assert False
    except f.Fail as e:
        assert 'bl -0x10' in str(e), str(e)
    # Later patch overwriting an invalid branch with a NOP: ok (final patched bytes are checked)
    run([(0x100, arm_branch(0x100, 0x7409828, link=True))], [(0x100, nop)])
    # Data/UTF-8 bytes in the text alignment gap that happen to match bl encoding: not scanned, so ok
    run([(0xE00, arm_branch(0xE00, 0x7409828, link=True))])


def write_bytes(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, 'wb') as fp:
        fp.write(data)


def test_switch_nso_mods():
    ips_bytes = make_ips32([(0x110, (0xD503201F).to_bytes(4, 'little'))])

    # Emulator mod with exefs/sdk + matching main .ips (issue #345): refused
    with tempfile.TemporaryDirectory() as d:
        ex = os.path.join(d, 'mods', 'Customizer', 'exefs')
        write_bytes(os.path.join(ex, 'sdk'), b'NSO0' + b'\x00' * 16)
        write_bytes(os.path.join(ex, BID + '.ips'), ips_bytes)
        try:
            f.collect_exefs_patches(d, BID)
            assert False
        except f.Fail as e:
            assert 'Customizer' in str(e) and 'exefs/sdk' in str(e) and BID in str(e), str(e)

    # Even with a .dll present, exefs/sdk + matching main .ips is still refused (the .ips would crash)
    with tempfile.TemporaryDirectory() as d:
        ex = os.path.join(d, 'mods', 'MixedBad', 'exefs')
        write_bytes(os.path.join(ex, 'sdk'), b'NSO0')
        write_bytes(os.path.join(ex, BID + '.ips'), ips_bytes)
        write_bytes(os.path.join(ex, 'mod.dll'), b'MZ')
        try:
            f.collect_exefs_patches(d, BID)
            assert False
        except f.Fail as e:
            assert 'MixedBad' in str(e) and 'exefs/sdk' in str(e), str(e)

    # Standalone emulator NSO mod (exefs/subsdk9, no .dll): refused
    with tempfile.TemporaryDirectory() as d:
        ex = os.path.join(d, 'mods', 'SkylineMod', 'exefs')
        write_bytes(os.path.join(ex, 'subsdk9'), b'NSO0')
        try:
            f.collect_exefs_patches(d, BID)
            assert False
        except f.Fail as e:
            assert 'SkylineMod' in str(e) and 'exefs/subsdk9' in str(e), str(e)

    # Arbitrary filename with NSO0 magic and no .dll: refused
    with tempfile.TemporaryDirectory() as d:
        ex = os.path.join(d, 'mods', 'WeirdNso', 'exefs')
        write_bytes(os.path.join(ex, 'custom_module.bin'), b'NSO0rest')
        try:
            f.collect_exefs_patches(d, BID)
            assert False
        except f.Fail as e:
            assert 'WeirdNso' in str(e) and 'exefs/custom_module.bin' in str(e), str(e)

    # Dual-format mod (PC recomp .dll + emulator subsdk9, no matching main patch): allowed
    with tempfile.TemporaryDirectory() as d:
        ex = os.path.join(d, 'mods', 'DualMod', 'exefs')
        write_bytes(os.path.join(ex, 'subsdk9'), b'NSO0')
        write_bytes(os.path.join(ex, OTHER_BID + '.ips'), ips_bytes)
        write_bytes(os.path.join(ex, 'dual.dll'), b'MZ')
        assert f.collect_exefs_patches(d, BID) == []

    # Normal main .ips mod + readme + subdir + disabled NSO mod: allowed
    with tempfile.TemporaryDirectory() as d:
        ex = os.path.join(d, 'mods', 'GoodPatch', 'exefs')
        os.makedirs(os.path.join(ex, 'subdir'))
        write_bytes(os.path.join(ex, BID + '.ips'), ips_bytes)
        write_bytes(os.path.join(ex, 'readme.txt'), b'notes')
        off = os.path.join(d, 'mods', '_DisabledEmulatorMod', 'exefs')
        write_bytes(os.path.join(off, 'sdk'), b'NSO0')
        patches = f.collect_exefs_patches(d, BID)
        assert len(patches) == 1 and patches[0][0] == 'GoodPatch', patches


def main():
    test_alignment_gaps()
    test_out_of_text_branches()
    test_switch_nso_mods()
    print('exefs_gap_test: ok')


if __name__ == '__main__':
    main()
