-- An indexer with tags is only searched for artists sharing one.
CREATE TABLE indexer_tags (
    indexer_id BIGINT NOT NULL REFERENCES indexers(id) ON DELETE CASCADE,
    tag_id     BIGINT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (indexer_id, tag_id)
);

-- Tags pushed with an indexer were only kept inside its stored resource.
INSERT INTO indexer_tags
SELECT DISTINCT i.id, t.id FROM indexers i
CROSS JOIN LATERAL jsonb_array_elements_text(
    CASE WHEN jsonb_typeof(i.prowlarr::jsonb -> 'tags') = 'array' THEN i.prowlarr::jsonb -> 'tags' ELSE '[]' END) x
JOIN tags t ON t.id::text = x
WHERE i.prowlarr IS NOT NULL;
