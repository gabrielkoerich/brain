UPDATE idempotency SET claim = '' WHERE result != '';
UPDATE idempotency SET claim = json_remove(claim, '$.added') WHERE result = '' AND json_valid(claim);
