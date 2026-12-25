"""Sends each search case of a manifest once and prints the work the server reports.

count_work.py MANIFEST BASE_URL [LABEL]

Start the server with REFHIR_SEARCH_WORK_HEADER=1. Each line is JSON: the case, the total, the
ids of the page, and the counters of the x-refhir-search-work header. This counts work. It does
not time requests.
"""
import json
import sys
import urllib.parse
import urllib.request

WORKLOADS = {
    "search": {"token", "string", "date", "reference", "quantity", "composite"},
    "complex": {"chain", "has", "include", "revinclude", "include-iterate", "sort",
                "total-accurate", "compartment"},
}


def get(base, path):
    request = urllib.request.Request(base + path, headers={"Accept": "application/fhir+json"})
    with urllib.request.urlopen(request, timeout=600) as response:
        work = response.headers.get("x-refhir-search-work", "")
        return json.load(response), dict(item.split("=") for item in work.split())


def server_id(base, synthea_id, cache):
    if synthea_id not in cache:
        query = urllib.parse.quote(f"https://github.com/synthetichealth/synthea|{synthea_id}")
        bundle, _ = get(base, f"/Patient?identifier={query}")
        cache[synthea_id] = bundle["entry"][0]["resource"]["id"]
    return cache[synthea_id]


def main():
    manifest = json.load(open(sys.argv[1]))
    base = sys.argv[2].rstrip("/")
    label = sys.argv[3] if len(sys.argv) > 3 else ""
    ids = {}
    for case in manifest["cases"]:
        workload = next((name for name, kinds in WORKLOADS.items() if case["name"] in kinds), None)
        if workload is None:
            continue
        path = case["path"]
        if case.get("patient"):
            path = path.replace("{patient}", server_id(base, case["patient"], ids))
        bundle, work = get(base, path)
        page = [entry["resource"]["id"] for entry in bundle.get("entry", [])
                if entry.get("search", {}).get("mode") == "match"]
        print(json.dumps({
            "label": label, "workload": workload, "name": case["name"], "path": case["path"],
            "expect": case.get("expect"), "total": bundle.get("total"), "page": page,
            "work": {key: int(value) for key, value in work.items()},
        }), flush=True)


if __name__ == "__main__":
    main()
