-- 'embed' when the source shows the target inside it with ![[...]], else 'link'
ALTER TABLE links ADD COLUMN kind TEXT NOT NULL DEFAULT 'link';
