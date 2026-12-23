#!/usr/bin/env python3
"""
generate_hw_ids.py — Fabricate a consistent, plausible Apple hardware identity
for presenting a Linux process as an Apple device (rustpush / iMessage bridges).

Every identifier is built from *public* format conventions, so you never need a
Mac or any hardware extraction:

  - Serial / MLB structure ... OpenCore `macserial/FORMAT.md`
  - UDID (Mac = random UUID) . The Apple Wiki (theapplewiki.com/wiki/UDID)
  - MAC OUI prefixes ......... IEEE OUI registry ("Apple, Inc.")
  - Model + Board IDs ........ public Mac model lists (mrmacintosh.com)

Apple validates *plausibility*, not authenticity, so a self-consistent
fabricated set is all that's required.

The generator follows three rules:
  1. Plausible format — each field matches its public convention (length/charset).
  2. Self-consistent  — serial/MLB year-week agree with the chosen model's era.
  3. Stable           — use --seed to pin a set (reproducible), or save the JSON
                        and reuse it. Never regenerate between sign-ins.

Usage:
    python3 scripts/generate_hw_ids.py                      # random Intel Mac
    python3 scripts/generate_hw_ids.py --model MacBookPro16,1
    python3 scripts/generate_hw_ids.py --list-models        # show model table
    python3 scripts/generate_hw_ids.py --seed myproject     # deterministic set
    python3 scripts/generate_hw_ids.py --format json --out rustpush/hardware-identity.json

Stdlib only — no pip installs. Maps onto rustpush's `OSConfig` trait fields:
    product_type, serial, mlb, udid, mac (ROM), board_id.
"""

import argparse
import json
import random
import string
import sys
import uuid

# --- Public reference data -------------------------------------------------

# Intel Mac models -> (board_id, era_year, description).
# Board IDs from public Mac model lists (mrmacintosh.com). Extend to add more.
INTEL_MODELS = {
    "MacBookPro14,3": ("Mac-551B86E5744E2388", 2017, "MacBook Pro 15-inch (Mid 2017)"),
    "MacBookPro15,1": ("Mac-937A206F2EE63C01", 2018, "MacBook Pro 15-inch (Mid 2018)"),
    "MacBookPro15,2": ("Mac-827FB448E656EC26", 2018, "MacBook Pro 13-inch (Mid 2018)"),
    "MacBookPro15,3": ("Mac-1E7E29AD0135F9BC", 2019, "MacBook Pro 15-inch (Mid 2019)"),
    "MacBookPro15,4": ("Mac-53FDB3D8DB8CA971", 2019, "MacBook Pro 13-inch (Mid 2019)"),
    "MacBookPro16,1": ("Mac-E1008331FDC96864", 2019, "MacBook Pro 16-inch (Late 2019)"),
    "MacBookPro16,2": ("Mac-E7203C0F68AA0004", 2020, "MacBook Pro 13-inch (2020)"),
    "MacBookPro16,3": ("Mac-5F9802EFE386AA28", 2020, "MacBook Pro 13-inch (2020)"),
    "MacBookPro16,4": ("Mac-A61BADE1FDAD7B05", 2020, "MacBook Pro 16-inch (2020)"),
}

# Serial "new 12-char" year encoding (OpenCore FORMAT.md): year -> allowed chars.
SERIAL_YEAR = {
    2010: "CD", 2011: "FG", 2012: "HJ", 2013: "KL", 2014: "MN",
    2015: "PQ", 2016: "RS", 2017: "TV", 2018: "WX", 2019: "YZ",
    2020: "CD", 2021: "FG",
}

# Serial "new 12-char" week encoding (subset of the OpenCore FORMAT.md table).
SERIAL_WEEK = list("123456789CDFGHJKLMNPQRTVWX")

# Illustrative 3-char manufacturing-location codes (new format). The list is not
# standardized/published anywhere; these are plausible examples (FORMAT.md).
LOCATIONS = ["F5K", "G6L", "C02", "HVK", "J41", "R93", "V4H", "W86"]

# Apple OUI prefixes (IEEE registry, "Apple, Inc."); suffix is randomized.
APPLE_OUIS = ["F01898", "A4D1D2", "A4CF99", "A4D18C", "A4D23E", "F004E1", "F01FC7"]

# Base-34-ish alphabet (no I/O to avoid ambiguity).
BASE34 = string.digits + "ABCDEFGHJKLMNPQRSTUVWXYZ"


def _rng(seed):
    """Seeded RNG: ints seed numerically, strings seed by their bytes."""
    if seed is None:
        return random.Random()
    try:
        return random.Random(int(seed))
    except ValueError:
        return random.Random(seed)


def _chars(rng, n, alphabet=BASE34):
    return "".join(rng.choice(alphabet) for _ in range(n))


def _digits(rng, n):
    return "".join(rng.choice(string.digits) for _ in range(n))


def _serial(rng, year, location):
    """New 12-char serial: LLL + Y + W + SSS + PPPP."""
    return (
        location
        + rng.choice(SERIAL_YEAR.get(year, "CD"))
        + rng.choice(SERIAL_WEEK)
        + _chars(rng, 3)
        + _chars(rng, 4)
    )


def _mlb(rng, year, location):
    """New 17-char MLB: LLL + Y + WW + III + AA + EEEE + CC.
    Logic board is manufactured slightly before the product (year-1 digit)."""
    return (
        location
        + str((year - 1) % 10)
        + _digits(rng, 2)   # week
        + _digits(rng, 3)   # item (numeric)
        + _chars(rng, 2)    # infix
        + _chars(rng, 4)    # product board (EEE)
        + _chars(rng, 2)    # suffix
    )


def _mac(rng):
    """12-hex MAC: Apple OUI prefix + random 3 bytes."""
    return rng.choice(APPLE_OUIS) + _chars(rng, 6, string.hexdigits.upper())


def _colon_mac(mac12):
    return ":".join(mac12[i:i + 2] for i in range(0, 12, 2))


def generate(model=None, seed=None):
    rng = _rng(seed)

    if model is None:
        model = rng.choice(list(INTEL_MODELS.keys()))
    if model not in INTEL_MODELS:
        # Graceful fallback for unknown models: generic board id + mid era.
        board_id, year, description = "Mac-0000000000000000", 2019, model
    else:
        board_id, year, description = INTEL_MODELS[model]

    location = rng.choice(LOCATIONS)
    mac = _mac(rng)

    return {
        "product_type": model,
        "model_description": description,
        "board_id": board_id,
        "era_year": year,
        "serial": _serial(rng, year, location),
        "mlb": _mlb(rng, year, location),
        "udid": str(uuid.UUID(int=rng.getrandbits(128), version=4)).upper(),
        "mac": _colon_mac(mac),
        "mac_rom": mac,  # 12-hex, no separators (iMessage "ROM" field)
    }


def _print_text(identity):
    print("Fabricated Apple hardware identity")
    print(f"  Model (product_type) : {identity['product_type']}  ({identity['model_description']})")
    print(f"  Board ID             : {identity['board_id']}")
    print(f"  Serial               : {identity['serial']}   (12-char, new format)")
    print(f"  MLB                  : {identity['mlb']}  (17-char, new format)")
    print(f"  UDID                 : {identity['udid']}")
    print(f"  MAC (ROM)            : {identity['mac']}   (rom: {identity['mac_rom']})")
    print()
    print("Reuse this set across sign-ins; don't regenerate between them.")


def main():
    p = argparse.ArgumentParser(
        description="Fabricate a consistent Apple hardware identity for rustpush/iMessage bridges.",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    p.add_argument("--model", help="Mac model identifier (default: random Intel Mac)")
    p.add_argument("--seed", help="seed for a reproducible set (int or string)")
    p.add_argument("--format", choices=["text", "json"], default="text", help="output format")
    p.add_argument("--out", help="write JSON to this file (implies json output)")
    p.add_argument("--list-models", action="store_true", help="list known models and exit")
    args = p.parse_args()

    if args.list_models:
        print(f"{'Model identifier':<18} {'Year':<6} Board ID / description")
        for m, (board, year, desc) in sorted(INTEL_MODELS.items()):
            print(f"{m:<18} {year:<6} {board}  ({desc})")
        return 0

    identity = generate(model=args.model, seed=args.seed)

    if args.out:
        with open(args.out, "w") as f:
            json.dump(identity, f, indent=2)
            f.write("\n")
        _print_text(identity)
        print(f"Wrote JSON -> {args.out}")
    elif args.format == "json":
        print(json.dumps(identity, indent=2))
    else:
        _print_text(identity)

    return 0


if __name__ == "__main__":
    sys.exit(main())
