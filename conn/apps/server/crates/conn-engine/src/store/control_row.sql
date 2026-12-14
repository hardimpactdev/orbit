json_object(
    'id', id, 'ordinal', coalesce(ordinal, body ->> '$.ordinal'), 'status', body ->> '$.status',
    'runId', body ->> '$.runId', 'rootNodeId', body ->> '$.rootNodeId',
    'completedAt', body ->> '$.completedAt', 'kind', body ->> '$.kind',
    'files', CASE WHEN kind='checkpoints'
        THEN coalesce(body ->> '$.filesTotal.count', json_array_length(body,'$.files')) END,
    'runAttemptId', body ->> '$.runAttemptId', 'parentNodeId', body ->> '$.parentNodeId'
)
