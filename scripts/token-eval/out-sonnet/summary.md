# Token-savings evaluation (claude-sonnet-5-5 via claude-code, effort medium)

Started 2026-12-16T22:04:28Z, 12 tasks x 3 arms x 3 repeats, seed 8, binary sha256 b5911a38324c694c. Warm-index failures: 0.

| arm | runs | errors | correct | citations ok | median input tok | median tool-output tok | median requests | total USD |
|---|---|---|---|---|---|---|---|---|
| full | 36 | 0 | 92% | 92% | 8678 | 1500 | 2 | 0.8328 |
| passages_cold | 36 | 0 | 92% | 100% | 6665 | 1057 | 3 | 0.4902 |
| passages_warm | 36 | 0 | 92% | 100% | 4637 | 1203 | 2 | 0.4648 |

Parity (a token-savings claim needs the passages arm at least as correct as full):
- passages_cold: PARITY (92% vs full 92%)
- passages_warm: PARITY (92% vs full 92%)
