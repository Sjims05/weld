"""Sorts every server-side mixin in a folder of Fabric mod jars by how a Rust compatibility layer could place it.

Usage: python -I scan_mixins.py <data dir>     (reads <data dir>/mods.json and <data dir>/jars/*.jar)

Jars are only read as zip files; nothing in them is run. Bundled jars (META-INF/jars) are scanned too and counted
under the mod that ships them. Fabric API's own modules are counted separately: a compatibility layer would
implement Fabric API itself, natively, once.

Categories for one injection:
  edge      start/end of a method, cancel, replace the whole method, accessor/invoker
  landmark  at a call, field access, constant or `new` inside a method (redirect, wrap, modify argument, ...)
  local     reads or changes a local variable (ModifyVariable, captured locals, @Local, LOAD/STORE)
  other     anything else (JUMP, MixinExtras expressions, unknown injectors)
"""

import io
import json
import struct
import sys
import zipfile
from collections import Counter, defaultdict
from pathlib import Path

MIXIN = "Lorg/spongepowered/asm/mixin/"
INJ = MIXIN + "injection/"
MX = "Lcom/llamalad7/mixinextras/"

# Annotation type -> category, for injectors whose category doesn't depend on @At.
FIXED = {
    MIXIN + "Overwrite;": "edge",
    MIXIN + "gen/Accessor;": "edge",
    MIXIN + "gen/Invoker;": "edge",
    MX + "injector/ModifyReturnValue;": "edge",
    MX + "injector/wrapmethod/WrapMethod;": "edge",
    INJ + "Redirect;": "landmark",
    INJ + "ModifyArg;": "landmark",
    INJ + "ModifyArgs;": "landmark",
    INJ + "ModifyConstant;": "landmark",
    MX + "injector/wrapoperation/WrapOperation;": "landmark",
    MX + "injector/WrapWithCondition;": "landmark",
    MX + "injector/v2/WrapWithCondition;": "landmark",
    MX + "injector/ModifyExpressionValue;": "landmark",
    MX + "injector/ModifyReceiver;": "landmark",
    INJ + "ModifyVariable;": "local",
}
INJECT = INJ + "Inject;"
LOCAL_PARAM = MX + "sugar/Local;"
EDGE_AT = {"HEAD", "RETURN", "TAIL"}
LANDMARK_AT = {"INVOKE", "INVOKE_ASSIGN", "INVOKE_STRING", "FIELD", "NEW", "CONSTANT"}
LOCAL_AT = {"LOAD", "STORE"}
RANK = ["edge", "landmark", "local", "other"]


# --- a minimal Java class file reader (constant pool, annotations) ---

class ClassFile:
    def __init__(self, data):
        self.d, self.p = data, 8
        n = self.u2()
        self.cp = [None] * n
        i = 1
        while i < n:
            tag = self.u1()
            if tag == 1:
                ln = self.u2()
                self.cp[i] = self.d[self.p:self.p + ln].decode("utf-8", "replace")
                self.p += ln
            elif tag in (3, 4):
                self.p += 4
            elif tag in (5, 6):
                self.p += 8
                i += 1
            elif tag in (7, 8, 16, 19, 20):
                self.cp[i] = ("ref", self.u2())
            elif tag in (9, 10, 11, 12, 17, 18):
                self.p += 4
            elif tag == 15:
                self.p += 3
            else:
                raise ValueError(f"bad constant pool tag {tag}")
            i += 1
        self.access = self.u2()
        self.name = self.cls(self.u2())
        self.p += 2  # super
        self.interfaces = [self.cls(self.u2()) for _ in range(self.u2())]
        self.fields = [self.member() for _ in range(self.u2())]
        self.methods = [self.member() for _ in range(self.u2())]
        self.annotations = self.attrs()["ann"]

    def u1(self):
        self.p += 1
        return self.d[self.p - 1]

    def u2(self):
        self.p += 2
        return struct.unpack_from(">H", self.d, self.p - 2)[0]

    def u4(self):
        self.p += 4
        return struct.unpack_from(">I", self.d, self.p - 4)[0]

    def cls(self, i):
        v = self.cp[i]
        return self.cp[v[1]] if isinstance(v, tuple) else v

    def member(self):
        self.p += 2
        name, desc = self.cp[self.u2()], self.cp[self.u2()]
        a = self.attrs()
        return {"name": name, "desc": desc, "ann": a["ann"], "param_ann": a["param_ann"]}

    def attrs(self):
        out = {"ann": [], "param_ann": []}
        for _ in range(self.u2()):
            name, ln = self.cp[self.u2()], self.u4()
            end = self.p + ln
            if name in ("RuntimeVisibleAnnotations", "RuntimeInvisibleAnnotations"):
                out["ann"] += [self.annotation() for _ in range(self.u2())]
            elif name in ("RuntimeVisibleParameterAnnotations", "RuntimeInvisibleParameterAnnotations"):
                for _ in range(self.u1()):
                    out["param_ann"] += [self.annotation() for _ in range(self.u2())]
            self.p = end
        return out

    def annotation(self):
        typ = self.cp[self.u2()]
        values = {}
        for _ in range(self.u2()):
            key = self.cp[self.u2()]
            values[key] = self.value()
        return (typ, values)

    def value(self):
        tag = chr(self.u1())
        if tag in "BCDFIJSZ":
            self.p += 2
            return None
        if tag == "s":
            return self.cp[self.u2()]
        if tag == "e":
            self.u2()
            return self.cp[self.u2()]
        if tag == "c":
            return self.cp[self.u2()]
        if tag == "@":
            return self.annotation()
        if tag == "[":
            return [self.value() for _ in range(self.u2())]
        raise ValueError(f"bad element tag {tag}")


def ats(values):
    """The @At values of an injector (`at` may be one annotation or a list)."""
    at = values.get("at")
    items = at if isinstance(at, list) else [at] if at else []
    return [a[1].get("value", "") for a in items if isinstance(a, tuple)]


def classify(member):
    """Category of one mixin method or field, or None if it's not an injector."""
    found = []
    for typ, values in member["ann"]:
        if typ in FIXED:
            found.append(FIXED[typ])
        elif typ == INJECT:
            points = ats(values)
            if values.get("locals") not in (None, "NO_CAPTURE"):
                found.append("local")
            elif all(p in EDGE_AT for p in points):
                found.append("edge")
            elif all(p in EDGE_AT | LANDMARK_AT for p in points):
                found.append("landmark")
            elif any(p in LOCAL_AT for p in points):
                found.append("local")
            else:
                found.append("other")
        elif typ.startswith(MX) and "injector" in typ:
            found.append("other")
        elif typ.startswith(INJ) and typ not in (INJ + "At;", INJ + "Slice;", INJ + "Desc;", INJ + "Coerce;"):
            found.append("other")
    if not found:
        return None
    cat = max(found, key=RANK.index)
    if cat in ("edge", "landmark") and any(t == LOCAL_PARAM for t, _ in member["param_ann"]):
        cat = "local"
    return cat


# --- walking the jars ---

def read_json(zf, name):
    try:
        return json.loads(zf.read(name).decode("utf-8", "replace"), strict=False)
    except (KeyError, json.JSONDecodeError):
        return None


def scan_jar(zf, mod, stats, seen_ids):
    meta = read_json(zf, "fabric.mod.json") or {}
    mod_id = meta.get("id", "?")
    if mod_id in seen_ids:
        return
    seen_ids.add(mod_id)
    bucket = "fabric-api" if mod_id.startswith("fabric-") or mod_id == "fabric-api" else mod
    if meta.get("environment") == "client":
        stats[bucket]["client_only_jars"] += 1
    else:
        configs = []
        for m in meta.get("mixins", []):
            if isinstance(m, str):
                configs.append(m)
            elif m.get("environment") != "client":
                configs.append(m["config"])
        for cfg_name in configs:
            cfg = read_json(zf, cfg_name)
            if not cfg:
                continue
            if cfg.get("plugin"):
                stats[bucket]["config_plugins"] += 1
            package = cfg.get("package", "").replace(".", "/")
            for cls in cfg.get("mixins", []) + cfg.get("server", []):
                path = f"{package}/{cls.replace('.', '/')}.class"
                try:
                    cf = ClassFile(zf.read(path))
                except KeyError:
                    continue
                scan_class(cf, stats[bucket])

    for info in zf.infolist():
        if info.filename.startswith("META-INF/jars/") and info.filename.endswith(".jar"):
            with zipfile.ZipFile(io.BytesIO(zf.read(info))) as inner:
                scan_jar(inner, mod, stats, seen_ids)


def scan_class(cf, s):
    s["mixin_classes"] += 1
    targets = []
    for typ, values in cf.annotations:
        if typ == MIXIN + "Mixin;":
            for key in ("value", "targets"):
                v = values.get(key)
                targets += v if isinstance(v, list) else [v] if v else []
    if targets and not any("net/minecraft" in t or "class_" in t or "net.minecraft" in t for t in targets):
        s["targets_other_mods"] += 1
    if cf.interfaces:
        s["adds_interfaces"] += 1
    for f in cf.fields:
        if not any(t == MIXIN + "Shadow;" for t, _ in f["ann"]):
            s["added_fields"] += 1
    for m in cf.methods:
        cat = classify(m)
        if cat:
            s[cat] += 1


def main():
    data = Path(sys.argv[1])
    mods = json.loads((data / "mods.json").read_text(encoding="utf-8"))
    stats = defaultdict(Counter)
    errors = []
    for m in mods:
        if m["server_side"] == "unsupported":
            continue
        jar = data / "jars" / f"{m['slug']}.jar"
        try:
            with zipfile.ZipFile(jar) as zf:
                stats[m["slug"]]["scanned"] = 1
                scan_jar(zf, m["slug"], stats, set())
        except Exception as e:  # noqa: BLE001
            errors.append(f"{m['slug']}: {e}")

    rows = []
    for m in mods:
        if m["server_side"] == "unsupported" or m["slug"] not in stats or m["slug"] == "fabric-api":
            continue
        s = stats[m["slug"]]
        worst = next((c for c in reversed(RANK) if s[c]), None)
        tier = {None: "no-mixins", "edge": "edge-only", "landmark": "landmark", "local": "local",
                "other": "other"}[worst]
        rows.append((m["slug"], tier, s))

    print(f"Scanned {len(rows)} mods with server-side code (plus Fabric API, counted on its own).\n")
    print("Mods by hardest server-side mixin they use:")
    for tier, n in Counter(t for _, t, _ in rows).most_common():
        print(f"  {tier:10} {n}")

    total = Counter()
    for _, _, s in rows:
        total.update({k: s[k] for k in RANK})
    n = sum(total.values())
    print(f"\nAll {n} server-side injections in those mods:")
    for k in RANK:
        print(f"  {k:9} {total[k]:5}  {100 * total[k] / max(n, 1):.0f}%")

    fa = stats["fabric-api"]
    print(f"\nFabric API (implemented natively by the layer): {sum(fa[k] for k in RANK)} injections, "
          + ", ".join(f"{k} {fa[k]}" for k in RANK))

    extra = Counter()
    for _, _, s in rows:
        extra.update({k: s[k] > 0 for k in ("added_fields", "adds_interfaces", "targets_other_mods",
                                            "config_plugins")})
    print("\nMods that also ...")
    print(f"  add fields to vanilla classes:      {extra['added_fields']}")
    print(f"  add interfaces to vanilla classes:  {extra['adds_interfaces']}")
    print(f"  mix into other mods' code:          {extra['targets_other_mods']}")
    print(f"  use a mixin config plugin:          {extra['config_plugins']}")

    print("\nPer mod (edge / landmark / local / other):")
    for slug, tier, s in rows:
        print(f"  {slug:32} {tier:10} {s['edge']:4} {s['landmark']:4} {s['local']:4} {s['other']:4}")
    if errors:
        print("\nErrors:", *errors, sep="\n  ")

    (data / "results.json").write_text(json.dumps(
        {slug: {"tier": tier, **s} for slug, tier, s in rows} | {"fabric-api": dict(fa)}, indent=1))


if __name__ == "__main__":
    main()
