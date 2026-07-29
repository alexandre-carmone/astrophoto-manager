#!/usr/bin/env python3
"""Regenerate `astro-server/data/dso.tsv` from public catalogues.

Run via `just dso-catalog`. The output is committed, so the build itself never
needs the network and never depends on a third party staying up.

Four sources, because no single one covers what astrophotographers actually
point at:

  OpenNGC       NGC + IC + Messier, with types, sizes, magnitudes and the
                common names that make a suggestion readable. CC-BY-SA-4.0.
  VizieR VII/20 Sharpless HII regions — the emission nebulae that dominate
                narrowband imaging and that OpenNGC does not carry.
  VII/220A      Barnard dark nebulae.
  VII/7A        Lynds dark nebulae.

Two things here are load-bearing and easy to get wrong:

  * Messier folding. M 31 and NGC 224 are one object. Emitting both would put
    two candidates in every Messier field, and the ambiguity check would then
    refuse to name the most recognisable objects in the sky. The Messier row
    wins the designation; the NGC/IC name becomes an alias.

  * `rank`. Geometry cannot tell you that a field holding both M 31 and a
    15th-magnitude anonymous companion is a picture of M 31. Prominence can.
"""

from __future__ import annotations

import csv
import math
import re
import sys
import urllib.request
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / "astro-server" / "data" / "dso.tsv"

OPENNGC = "https://raw.githubusercontent.com/mattiaverga/OpenNGC/master/database_files/"
VIZIER = "https://vizier.cds.unistra.fr/viz-bin/asu-tsv"

# OpenNGC type codes we keep, mapped to the short forms the app displays.
# Everything absent from this map is dropped: `Dup` and `NonEx` are not objects,
# and `*`, `**` and `Other` are not things anyone frames a picture around.
TYPES = {
    "G": "G",
    "GPair": "GPair",
    "GTrpl": "GTrpl",
    "GGroup": "GGroup",
    "OCl": "OC",
    "GCl": "GC",
    "Cl+N": "Cl+N",
    "PN": "PN",
    "HII": "HII",
    "Neb": "Neb",
    "RfN": "RfN",
    "EmN": "EmN",
    "SNR": "SNR",
    "DrkN": "DN",
    "*Ass": "*Ass",
}

# Catalogue prefixes worth keeping as aliases, in the spelling OpenNGC uses.
ALIAS_PREFIXES = ("NGC", "IC", "SH 2-", "LBN", "LDN", "B ", "Cr ", "Mel ", "Ced", "vdB")


def norm_key(raw: str) -> str:
    """Mirror of `resolve::normalize_key`: uppercase, alphanumerics only."""
    return re.sub(r"[^A-Z0-9]", "", raw.upper())


def fetch(url: str, dest: Path) -> Path:
    if dest.exists():
        print(f"  cached {dest.name}", file=sys.stderr)
        return dest
    print(f"  fetching {dest.name}", file=sys.stderr)
    with urllib.request.urlopen(url, timeout=120) as r:
        dest.write_bytes(r.read())
    return dest


def sexagesimal_to_deg(ra: str, dec: str) -> tuple[float, float] | None:
    try:
        h, m, s = (float(x) for x in ra.split(":"))
        dd, dm, ds = (float(x) for x in dec.lstrip("+-").split(":"))
    except ValueError:
        return None
    sign = -1.0 if dec.strip().startswith("-") else 1.0
    return (h + m / 60 + s / 3600) * 15.0, sign * (dd + dm / 60 + ds / 3600)


def split_designation(name: str) -> tuple[str, str, str] | None:
    """`NGC0224` -> ('NGC 224', 'NGC', '224'). Keeps component letters."""
    m = re.fullmatch(r"([A-Za-z]+)0*(\d+)([A-Za-z]*)", name.strip())
    if not m:
        return None
    cat, num, suffix = m.group(1).upper(), m.group(2), m.group(3).upper()
    return f"{cat} {num}{suffix}", cat, f"{num}{suffix}"


class Entry:
    __slots__ = (
        "designation", "norm", "catalog", "number", "common", "type",
        "ra", "dec", "maj", "min", "mag", "rank", "aliases",
    )

    def __init__(self, designation, catalog, number, otype, ra, dec, rank):
        self.designation = designation
        self.norm = norm_key(designation)
        self.catalog = catalog
        self.number = number
        self.common = ""
        self.type = otype
        self.ra = ra
        self.dec = dec
        self.maj = ""
        self.min = ""
        self.mag = ""
        self.rank = rank
        self.aliases: set[str] = set()


def load_openngc(paths: list[Path]) -> tuple[list[Entry], dict[str, str]]:
    """Returns the NGC/IC/Messier entries and a normalized name -> common name
    map, used to give the Sharpless and dark-nebula entries readable names."""
    rows = []
    for p in paths:
        with p.open(encoding="utf-8") as fh:
            rows.extend(csv.DictReader(fh, delimiter=";"))

    common_by_alias: dict[str, str] = {}
    for r in rows:
        names = [n.strip() for n in (r.get("Common names") or "").split(",") if n.strip()]
        if not names:
            continue
        for ident in (r.get("Identifiers") or "").split(","):
            ident = ident.strip()
            if ident:
                common_by_alias.setdefault(norm_key(ident), names[0])
        common_by_alias.setdefault(norm_key(r["Name"]), names[0])

    entries: list[Entry] = []
    # Messier number -> the rows carrying it, so duplicates can be folded.
    messier: dict[str, list[tuple[dict, Entry]]] = {}

    for r in rows:
        otype = TYPES.get((r.get("Type") or "").strip())
        if not otype:
            continue
        split = split_designation(r["Name"])
        if not split:
            continue
        designation, cat, number = split
        coords = sexagesimal_to_deg((r.get("RA") or "").strip(), (r.get("Dec") or "").strip())
        if not coords:
            continue

        # A component letter (NGC 2237A) is a piece of a larger object, almost
        # never the subject; keep it addressable but let the parent outrank it.
        rank = 45 if not number.isdigit() else 60
        e = Entry(designation, cat, number, otype, coords[0], coords[1], rank)

        maj, mn = (r.get("MajAx") or "").strip(), (r.get("MinAx") or "").strip()
        e.maj, e.min = maj, mn
        e.mag = (r.get("V-Mag") or "").strip() or (r.get("B-Mag") or "").strip()

        names = [n.strip() for n in (r.get("Common names") or "").split(",") if n.strip()]
        if names:
            e.common = names[0]
            e.rank = max(e.rank, 90)
            e.aliases.update(norm_key(n) for n in names)

        for ident in (r.get("Identifiers") or "").split(","):
            ident = ident.strip()
            if ident.startswith(ALIAS_PREFIXES):
                e.aliases.add(norm_key(ident))

        m_num = (r.get("M") or "").strip()
        if m_num:
            messier.setdefault(str(int(m_num)), []).append((r, e))
        else:
            entries.append(e)

    # Fold: the largest member wins the Messier designation, the rest become
    # aliases of it. `M 31` is what people type and what capture software writes.
    for num, members in messier.items():
        def size(pair):
            try:
                return float((pair[0].get("MajAx") or "0").strip() or 0)
            except ValueError:
                return 0.0

        members.sort(key=size, reverse=True)
        _, primary = members[0]
        for _, other in members:
            primary.aliases.add(other.norm)
            primary.aliases.update(other.aliases)
            if not primary.common and other.common:
                primary.common = other.common
        primary.aliases.discard(f"M{num}")
        primary.designation = f"M {num}"
        primary.norm = f"M{num}"
        primary.catalog, primary.number = "M", num
        primary.rank = 100
        entries.append(primary)

    return entries, common_by_alias


def load_vizier(cache: Path, source: str, id_col: str, size_col: str) -> list[list[str]]:
    slug = source.replace("/", "_")
    url = (
        f"{VIZIER}?-source={source}&-out={id_col}&-out=_RAJ2000&-out=_DEJ2000"
        f"&-out={size_col}&-out.max=2500&-out.form=TSV"
    )
    path = fetch(url, cache / f"{slug}.tsv")
    out = []
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line or line.startswith("#"):
            continue
        cols = [c.strip() for c in line.split("\t")]
        # Skip the three header rows VizieR emits: names, units, dashes.
        if len(cols) < 4 or cols[0] in (id_col, "") or cols[0].startswith("---"):
            continue
        out.append(cols)
    return out


def main() -> int:
    cache = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("/tmp/dso-build")
    cache.mkdir(parents=True, exist_ok=True)
    print("Sources:", file=sys.stderr)

    ngc = fetch(OPENNGC + "NGC.csv", cache / "NGC.csv")
    add = fetch(OPENNGC + "addendum.csv", cache / "addendum.csv")
    entries, common_by_alias = load_openngc([ngc, add])

    by_norm = {e.norm: e for e in entries}

    def add_entry(e: Entry) -> None:
        # OpenNGC wins a collision: it carries type, magnitude and a real size.
        if e.norm in by_norm:
            by_norm[e.norm].aliases.update(e.aliases)
            return
        by_norm[e.norm] = e
        entries.append(e)

    def name_it(e: Entry) -> None:
        common = common_by_alias.get(e.norm)
        if common:
            e.common = common
            e.rank = max(e.rank, 90)
            e.aliases.add(norm_key(common))

    for num, ra, dec, diam in load_vizier(cache, "VII/20/catalog", "Sh2", "Diam"):
        e = Entry(f"Sh2-{int(num)}", "SH2", str(int(num)), "HII", float(ra), float(dec), 75)
        e.maj = e.min = diam or ""
        e.aliases.add(norm_key(f"SH 2-{int(num)}"))
        name_it(e)
        add_entry(e)

    for num, ra, dec, diam in load_vizier(cache, "VII/220A/barnard", "Barn", "Diam"):
        num = num.strip()
        e = Entry(f"B {num}", "B", num, "DN", float(ra), float(dec), 40)
        e.maj = e.min = diam or ""
        e.aliases.add(norm_key(f"Barnard {num}"))
        name_it(e)
        add_entry(e)

    for num, ra, dec, area in load_vizier(cache, "VII/7A/ldn", "LDN", "Area"):
        e = Entry(f"LDN {int(num)}", "LDN", str(int(num)), "DN", float(ra), float(dec), 40)
        if area:
            # Area in square degrees; treat it as a disc to get a diameter.
            e.maj = e.min = f"{2 * math.sqrt(float(area) / math.pi) * 60:.1f}"
        name_it(e)
        add_entry(e)

    entries.sort(key=lambda e: (-e.rank, e.catalog, e.number))

    OUT.parent.mkdir(parents=True, exist_ok=True)
    with OUT.open("w", encoding="utf-8", newline="\n") as fh:
        fh.write(
            "# Deep-sky object catalogue for field identification. Generated by\n"
            "# scripts/build_dso_catalog.py — do not edit by hand; run `just dso-catalog`.\n"
            "# Sources: OpenNGC (CC-BY-SA-4.0), VizieR VII/20, VII/220A, VII/7A.\n"
            "# designation\tcommon_name\ttype\tra_deg\tdec_deg\tmaj_arcmin\tmin_arcmin\tmag\trank\taliases\n"
        )
        for e in entries:
            aliases = sorted(a for a in e.aliases if a and a != e.norm)
            fh.write(
                "\t".join([
                    e.designation, e.common, e.type,
                    f"{e.ra:.5f}", f"{e.dec:.5f}",
                    e.maj, e.min, e.mag, str(e.rank), "|".join(aliases),
                ]) + "\n"
            )

    named = sum(1 for e in entries if e.common)
    print(
        f"Wrote {len(entries)} objects ({named} named, "
        f"{OUT.stat().st_size / 1024:.0f} KiB) to {OUT}",
        file=sys.stderr,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
