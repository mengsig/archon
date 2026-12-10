# Release 1.7.1 benchmark

Hard set v3, paired by block: each block runs the same task on every arm.
Archon 1.7.1 is paired with Aether 1.5.3.

## v3.1 grader (official)

The raw v3 grader had two bugs. The official v3.1 grader (Aether
`bench/release-set/v3.1`) re-graded the same Haiku 5.5 run of Archon 1.7.1
over Aether 1.5.3; no task was run again for it.

| Arm | Blocks | v3.1 grader | Raw v3 grader (buggy), same rows |
| --- | ---: | ---: | ---: |
| Archon 1.7.1 over Aether 1.5.3 | 110 | 107/110 (97.3%) | 50 |
| Native Claude Code | 110 | 95/110 (86.4%) | 48 |
| Archon 1.7.1 over next | 31 | 30/31 (96.8%) | not recorded |

Aether 1.5.3 alone was not in this run. Its own v3.1 figure is 330/378
(87.3%), from a separate run that is not paired with these blocks.

## Raw v3 grader (buggy)

These are the counts the release gate first recorded, graded by the raw v3
grader with its two bugs. By operator decision the runs were stopped at 109
paired Haiku blocks and 40 paired Luna blocks.

| Model | Blocks | Archon | Native | Aether 1.5.3 |
| --- | ---: | ---: | ---: | ---: |
| Haiku 5.5 | 109 | 50 | 47 | 46 |
| Luna | 40 | 14 | 18 | 15 |

An earlier audit re-grade of these runs, made before the v3.1 grader, fixed
the same two bugs for the Archon and native arms only: Haiku Archon 85
against native 76, Luna Archon 17 against native 18. The v3.1 grader above
supersedes it for Haiku; Luna has no v3.1 re-grade.

## Cost and time per block

From the raw v3 runs.

| Model | Arm | Cost per block | Time per block |
| --- | --- | ---: | ---: |
| Haiku 5.5 | Archon | $0.158 | 409 s |
| Haiku 5.5 | Native | $0.040 | 155 s |
| Luna | Archon | not recorded | about 1030 s |
| Luna | Native | not recorded | 132 s |

Costs are notional API-equivalent figures for subscription usage, not
charges.

## Known issue

In the raw v3 runs, 17 of the Haiku failures and 4 of the Luna failures are
one loop: a reviewer ends without a structured result, Archon sends the
repair message to that already finished reviewer, and then delegates
reviewers again. These trials are counted as failures in the Archon counts.
Archon 1.7.2 fixes the loop.
