"""IDS BBSK Appendix 7 (Matica tarifných jednotiek a povolených ciest) -> ids_bbsk_routes.json.

For every pair of zones the PDF lists the zones a passenger may be in while a ticket between them is valid (a Časovka
covers exactly these). Usage: python ids_routes.py <Priloha-7.pdf> <out.json>. Needs PyMuPDF.

Output: {"names": {zone: name}, "routes": [[zone, ...], ...], "pairs": {"a-b": index into routes}}; identical route
lists are stored once. Row layout by x position: from zone ~66, its name, to zone ~180, its name, units ~290, route >= 310.
"""
import json
import sys

import fitz


def rows(pdf):
    for page in fitz.open(pdf):
        lines = {}
        for x0, y0, _x1, _y1, text, *_ in page.get_text("words"):
            lines.setdefault(round(y0), []).append((x0, text))
        for y in sorted(lines):
            yield sorted(lines[y])


def parse(pdf):
    names, pairs, row = {}, {}, None
    for words in rows(pdf):
        start = [t for x, t in words if 55 <= x < 80 and t.isdigit()]
        route = [int(t.rstrip(",")) for x, t in words if x >= 310 and t.rstrip(",").isdigit()]
        if start:
            to = [t for x, t in words if 170 <= x < 200 and t.isdigit()]
            if not to:
                continue
            row = (int(start[0]), int(to[0]))
            pairs[row] = list(route)
            # names: between the codes (first line only; wrapped names lose their second line, enough for a list)
            names.setdefault(row[0], " ".join(t for x, t in words if 95 <= x < 170))
            names.setdefault(row[1], " ".join(t for x, t in words if 200 <= x < 280))
        elif row is not None:
            pairs[row].extend(route)
    return names, pairs


def main(pdf, out):
    names, pairs = parse(pdf)
    lists, index, keyed = [], {}, {}
    for (a, b), route in sorted(pairs.items()):
        key = tuple(sorted(set(route)))
        if key not in index:
            index[key] = len(lists)
            lists.append(list(key))
        keyed[f"{a}-{b}"] = index[key]
    with open(out, "w", encoding="utf-8") as f:
        json.dump({"names": {str(k): v for k, v in sorted(names.items())}, "routes": lists, "pairs": keyed}, f, ensure_ascii=False, separators=(",", ":"))
    print(f"{len(keyed)} pairs, {len(lists)} distinct routes, {len(names)} zones")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
