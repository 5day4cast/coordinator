# Fast UI checks

Run `bash scripts/lab-ui-check.sh` from a Coordinator checkout on lab-builder.
The command runs the template JavaScript unit tests with two test workers and a 2 GiB memory limit.
It uses private checkout admission, so a separate checkout can run beside a bounded background campaign.
Run the script directly, or under `lab-job`; do not wrap it in another `lab-gate`.

These tests load template JavaScript directly and mock browser and WASM interfaces.
They require Node.js, without npm installation, a Rust build, a WASM build, or running application services.
They provide early feedback. Rust verification and browser end-to-end tests remain required.

GitHub CI runs the same unit suite as the independent `UI Unit Tests` job.
The end-to-end job requires its success together with the native and WASM build results.
