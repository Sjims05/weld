# Mixin survey of the top 100 Fabric mods (2026-12-09)

How many popular Fabric mods a Rust compatibility layer could run, judged by the mixins they use.

```powershell
python -I fetch_mods.py data --download   # top 100 Fabric mods on Modrinth; downloads the 57 with server-side code
python -I scan_mixins.py data             # classifies every server-side mixin; writes data/results.json
```

## Results

- 43 of the top 100 are client-only: they run on the player's Fabric client and need nothing from the server.
- 8 are performance mods for Java's server (Lithium, C2ME, ModernFix, FerriteCore, Krypton, MemoryLeakFix,
  Debugify, Packet Fixer): not needed on a Rust server.
- The other 48, by the hardest server-side mixin they use:

| Hardest mixin             | Mods | Meaning for the layer                                         |
|---------------------------|------|---------------------------------------------------------------|
| none                      | 17   | needs only the vanilla stand-in classes and Fabric API        |
| start/end/cancel/replace  | 12   | mappable with the Java→Rust method table                      |
| landmark (call, field)    | 6    | automatic where the Rust function has the same landmark       |
| local variables           | 11   | needs the local-matching rules; hand fixes for misses         |
| other                     | 2    | Cobblemon, owo-lib: 4 injections in total need special work   |

Their 945 server-side injections: 63% start/end, 22% landmark, 15% local, under 1% other.
Fabric API's own 1346 injections are left out: the layer would implement Fabric API natively once.

29 of the 48 add fields to vanilla classes and 27 add interfaces, so the stand-ins must support extra
per-object data and interfaces. 11 mix into other mods' code (Java to Java, no Rust mapping needed).

## Content mods (`--content`, data in `data-content/`)

The top 100 Fabric content mods with server-side code (no libraries or optimisation mods):

| Hardest mixin             | Mods |
|---------------------------|------|
| none                      | 28   |
| start/end/cancel/replace  | 23   |
| landmark (call, field)    | 13   |
| local variables           | 32   |
| other                     | 4    |

Their 2669 server-side injections: 63% start/end, 26% landmark, 11% local, under 1% other. Mods that use
locals use few (median 3); Create is the outlier with 74 of 462. Many of the mods without mixins are
datapack-style world generation (Terralith, YUNG's structures, Incendium): those need datapack support,
not the Java layer. 35 add fields to vanilla classes, 33 add interfaces, 21 mix into other mods.

Biggest: Create (462 injections), Carpet (280), Create: Steam 'n' Rails (265), Aether (203),
Vanilla Backport (184), Supplementaries (123), Cobblemon (116).
