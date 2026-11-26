---
name: rollback
title: Rollback plan
tags: [ops, deploy]
scope: global
---

# Rollback plan

The deploy saves the index before each release. A rollback restores that copy, because an older binary refuses a newer schema.

## Checks

Run the smoke test after the restore. The marker word is zebrafinch.
