-- A deploy queued again because a Tugport restart cut off this one; a retry is never retried.
ALTER TABLE deploys ADD COLUMN retry_of TEXT;
