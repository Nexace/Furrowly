# ONNX Runtime 1.31.0 licence files

`furrowly-rerank` (the reranker and embedding worker) links the ONNX Runtime static library that the
`ort` crate downloads at build time (`ort-sys` 2.0.0-rc.15, `ms@1.31.0` in its `dist.tsv`). ONNX Runtime is
MIT licensed; its third-party notices must accompany any release that ships the worker.

| File | Source | SHA-256 |
| --- | --- | --- |
| `LICENSE` | https://raw.githubusercontent.com/microsoft/onnxruntime/v1.31.0/LICENSE | `2f07c72751aed99790b8a4869cf2311df85a860b22ded05fa22803587a48922c` |
| `ThirdPartyNotices.txt` | https://raw.githubusercontent.com/microsoft/onnxruntime/v1.31.0/ThirdPartyNotices.txt | `143764b952fdb1a7c69ce653bfba74a7744d6a8a573bfb73e235fba356c83de3` |

Copied unmodified on 2026-12-10. When the `ort` pin moves to another ONNX Runtime version, replace both
files from the matching tag and update this table and the folder name.
