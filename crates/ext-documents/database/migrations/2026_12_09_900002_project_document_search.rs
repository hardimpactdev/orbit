use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE VIRTUAL TABLE project_document_search USING fts5(
            project, name, path, body, body_version UNINDEXED,
            tokenize = 'unicode61 remove_diacritics 2'
        )",
        "WITH RECURSIVE tree(id, project_id, name, path) AS (
            SELECT id, project_id, name, name FROM project_document_entries WHERE parent_id IS NULL
            UNION ALL
            SELECT e.id, e.project_id, e.name, tree.path || '/' || e.name
            FROM tree JOIN project_document_entries e
              ON e.project_id = tree.project_id AND coalesce(e.parent_id, 0) = tree.id
        ) INSERT INTO project_document_search (rowid, project, name, path)
          SELECT id, project_id, name, path FROM tree",
        "CREATE TRIGGER project_document_search_insert AFTER INSERT ON project_document_entries BEGIN
            INSERT INTO project_document_search (rowid, project, name, path)
            VALUES (new.id, new.project_id, new.name,
                    coalesce((SELECT path || '/' FROM project_document_search WHERE rowid = new.parent_id), '') || new.name);
        END",
        "CREATE TRIGGER project_document_search_move AFTER UPDATE OF name, parent_id ON project_document_entries
        WHEN new.name != old.name OR new.parent_id IS NOT old.parent_id BEGIN
            UPDATE project_document_search SET name = tree.name, path = tree.path
            FROM (
                WITH RECURSIVE subtree(id, name, path) AS MATERIALIZED (
                    SELECT new.id, new.name,
                           coalesce((SELECT path || '/' FROM project_document_search WHERE rowid = new.parent_id), '') || new.name
                    UNION ALL
                    SELECT e.id, e.name, s.path || '/' || e.name
                    FROM subtree s JOIN project_document_entries e
                      ON e.project_id = new.project_id AND coalesce(e.parent_id, 0) = s.id
                ) SELECT * FROM subtree
            ) tree WHERE project_document_search.rowid = tree.id;
        END",
        "CREATE TRIGGER project_document_search_delete AFTER DELETE ON project_document_entries BEGIN
            DELETE FROM project_document_search WHERE rowid = old.id;
        END",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
