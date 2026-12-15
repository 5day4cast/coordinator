# hls.js 1.7.5

`hls.light.min.mjs` is `dist/hls.light.min.mjs` from the npm package `hls.js@1.7.5`, unmodified
(<https://registry.npmjs.org/hls.js/-/hls.js-1.7.5.tgz>, Apache-2.0, see `LICENSE`). The Watch
party's Street Level channel imports it to play live traffic cameras' HLS streams. The light build
leaves out subtitles, alternate audio and DRM, which the cameras do not use.

- sha384: `1j7D8H940A5QvXlQ9d3kofzhRXWig2cXw6Ki6MIXrhnizrgRT6MkjBENLAcx/drz`
- tarball integrity: `sha512-QeE7+eC4fQ5LoeUbfg86tf6M5Nr9LMPMtRCRN42SsKM7AAKGjNULFFlWfKlNZDtBbFBmwQ8VM/pKIcx7TvNE5g==`
  (the integrity npm publishes for the tarball)

Check it with:

```sh
openssl dgst -sha384 -binary hls.light.min.mjs | base64
```
