# Packages built for older `weld_api` versions

Kept as built, to test that they still load on today's server (`a_package_built_for_0_1_0_still_loads` in
`mods/steel/weld_api/src/package.rs`). `weld steel test` copies them in next to the freshly built test packages.

- `hello_wasm_0.1.0.weld`: `tests/packages/hello_wasm` as of tag `v0.2.1`, against `weld:api@0.1.0`.

Add one each time the interface gets a new version, built from the last tag before the change.
