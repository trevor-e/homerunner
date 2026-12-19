---
id: q-bc1e
title: 'Keep MBX_TARGET_VIEWS=0 in the runner image: every slot checks a repo out at the same path, so mbx managed targets in the shared ~/.cache/mbx store would be shared by concurrent jobs of one repo'
paths: [images/runner/Dockerfile]
severity: gotcha
status: active
source: t-97bf
fixed_by: null
---
Keep MBX_TARGET_VIEWS=0 in the runner image: every slot checks a repo out at the same path, so mbx managed targets in the shared ~/.cache/mbx store would be shared by concurrent jobs of one repo
