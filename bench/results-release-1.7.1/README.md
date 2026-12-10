# Release 1.7.1 benchmark

Hard set v3, three arms per block: Archon 1.7.1, native (the model's own CLI
alone) and Aether 1.5.3. Two models: Haiku 5.5 and Luna. Each block runs
the same task on every arm, so the arms are paired by block.

**Source.** The pass counts, costs and times below are the release-gate bench
runs of Archon 1.7.1 with Aether 1.5.3, as the release orchestrator recorded
them. The corrected rows are an audit re-grade of those same runs with two
v3 grader bugs fixed; no task was run again for them. The raw run data are
not committed here.

**Stopped early.** By operator decision the runs were stopped at 109 paired
Haiku blocks and 40 paired Luna blocks, not at a planned block count.

## Results

| Model | Blocks | Archon | Native | Aether 1.5.3 |
| --- | ---: | ---: | ---: | ---: |
| Haiku 5.5, raw v3 | 109 | 50 | 47 | 46 |
| Haiku 5.5, corrected | 109 | 85 | 76 | not re-graded |
| Luna, raw v3 | 40 | 14 | 18 | 15 |
| Luna, corrected | 40 | 17 | 18 | not re-graded |

The audit re-grade covered the Archon and native arms only.

## Cost and time per block

| Model | Arm | Cost per block | Time per block |
| --- | --- | ---: | ---: |
| Haiku 5.5 | Archon | $0.158 | 409 s |
| Haiku 5.5 | Native | $0.040 | 155 s |
| Luna | Archon | not recorded | about 1030 s |
| Luna | Native | not recorded | 132 s |

Costs are notional API-equivalent figures for subscription usage, not
charges.

## Known issue

17 of the Haiku failures and 4 of the Luna failures are one loop: a reviewer
ends without a structured result, Archon sends the repair message to that
already finished reviewer, and then delegates reviewers again. These trials
are counted as failures in the raw and corrected Archon counts. Archon 1.7.2 fixes the loop.

## Verdict

On Haiku, raw, Archon passes more blocks than native and Aether (50, 47,
46). Corrected, where only Archon and native were re-graded, Archon passes
85 against native's 76. Archon costs about 4 times native and takes 2.6
times its time. On Luna, Archon passes fewer blocks than native, raw (14 against
18) and corrected (17 against 18), and takes about 8 times as long. The
known issue above accounts for part of both gaps.
