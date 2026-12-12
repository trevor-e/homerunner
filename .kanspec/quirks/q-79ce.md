---
id: q-79ce
title: Cargo 1.100 (host stable) lays out target/<profile>/build/<pkg>/<hash>/{fingerprint,out} with no .fingerprint/ dir; runner toolchains (1.97) use the classic .fingerprint/deps layout. The build-cache trim must handle both.
paths: [images/runner/build-cache.py]
severity: gotcha
status: active
source: t-032e
fixed_by: null
---
Cargo 1.100 (host stable) lays out target/<profile>/build/<pkg>/<hash>/{fingerprint,out} with no .fingerprint/ dir; runner toolchains (1.97) use the classic .fingerprint/deps layout. The build-cache trim must handle both.
