---
name: assessing-pr-risk
description: Assess the risk of a Flox pull request for agent review.
---

Use [Warp’s merge-risk skill](references/warp-merge-risk/SKILL.md) to assess the PR, with the following repo specific guidance:

- When rating impact, undocumented, hidden features that don't impact released features can be considered low risk.
- When rating impact, give changes to core functionality more weight, even if the change is small.
- Changes don't need screenshots or recordings for verification
