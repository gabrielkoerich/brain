---
name: run-tests-first
description: Alice wants the test suite run before every review request
metadata:
  node_type: memory
  type: feedback
  originSessionId: 00000000-0000-4000-8000-000000000001
  modified: 2026-09-21T16:44:41.247Z
---

Run the whole test suite before asking for a review. Alice has gone through `src/cart/checkout.ts` and others and sent back pull requests whose tests failed on her machine.

**Why:** A failing test found in review costs a second round for both people.

**How to apply:** Run the full suite, not only the tests of the changed file. See [[review-checklist]].

Alice repeated this after two pull requests in one week came back for the same reason. See [[flaky-tests]] for the tests that fail at random.
