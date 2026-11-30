WITH bounds AS (SELECT statement_timestamp() AS until)
SELECT offer.id AS "offer_id!", stats.samples AS "samples!",
       stats.succeeded AS "succeeded!", stats.unconfirmed AS "unconfirmed!", stats.median_ms,
       0::bigint AS "settled_samples!", NULL::text AS settled_usd_nanos
FROM jsonb_to_recordset($5::jsonb) AS offer (
    id text, provider text, binding_digest text, upstream_model text, applied_output jsonb
)
CROSS JOIN bounds w
CROSS JOIN LATERAL (
    SELECT count(*) AS samples, count(sample.succeeded_at) AS succeeded, count(sample.uncertain_at) AS unconfirmed,
           round(percentile_cont(0.5) WITHIN GROUP (
               ORDER BY extract(epoch FROM sample.succeeded_at - sample.sent_at) * 1000
           ) FILTER (WHERE sample.succeeded_at IS NOT NULL))::bigint AS median_ms
    FROM (
        SELECT r.succeeded_at, r.uncertain_at, r.provider_submit_started_at AS sent_at
        FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
        JOIN LATERAL (
            SELECT candidate FROM jsonb_array_elements(
                CASE WHEN jsonb_typeof(r.quote->'candidates') = 'array'
                     THEN r.quote->'candidates' ELSE '[]'::jsonb END
            ) AS candidate
            WHERE candidate->>'offer_id' = offer.id
            LIMIT 1
        ) saved ON true
        WHERE r.account_id = $1 AND r.project_id = $2
          AND coalesce(r.client_ref, '') = coalesce($3::text, '')
          AND r.adapter = 'openai_compatible_chat'
          AND r.provider_submit_started_at IS NOT NULL AND r.provider_submit_started_at >= r.created_at
          AND p.upstream_handle IS NOT NULL AND p.upstream_handle <> ''
          AND (r.succeeded_at IS NOT NULL OR r.uncertain_at IS NOT NULL OR r.failed_at IS NOT NULL)
          AND (r.succeeded_at IS NOT NULL
               OR (r.failed_at IS NOT NULL AND p.error_code = 'provider_required_tool_missing')
               OR (r.uncertain_at IS NOT NULL AND p.error_code = 'provider_stream_interrupted'))
          AND r.created_at >= w.until - $6::integer * interval '24 hours' AND r.created_at < w.until
          AND coalesce(r.succeeded_at, r.failed_at, r.uncertain_at) >= r.provider_submit_started_at
          AND coalesce(r.succeeded_at, r.failed_at, r.uncertain_at) < w.until
          AND jsonb_hash_extended(r.quote #> '{input,workload}', 0) = jsonb_hash_extended($4::jsonb, 0)
          AND r.quote #> '{input,workload}' = $4::jsonb
          AND (CASE WHEN r.quote #>> '{input,operation,kind}' IS NOT NULL THEN jsonb_build_object(
              'kind', r.quote #>> '{input,operation,kind}',
              'features', coalesce(r.quote #> '{input,operation,features}', '[]'::jsonb),
              'asset_roles', coalesce((
                  SELECT jsonb_object_agg(role, amount)
                  FROM (
                      SELECT asset->>'kind' AS role, count(*) AS amount
                      FROM jsonb_array_elements(
                          CASE WHEN jsonb_typeof(r.quote #> '{input,operation,assets}') = 'array'
                               THEN r.quote #> '{input,operation,assets}' ELSE '[]'::jsonb END
                      ) AS asset
                      WHERE asset->>'kind' IS NOT NULL
                      GROUP BY asset->>'kind'
                  ) declared
              ), '{}'::jsonb)
          ) END) IS NOT DISTINCT FROM $8::jsonb
          AND coalesce(p.route_retries->-1->'decision'->>'next_offer_id', r.offer_id) = offer.id
          AND r.provider = offer.provider
          AND p.binding_digest = offer.binding_digest AND p.upstream_model = offer.upstream_model
          AND nullif(saved.candidate->'applied_output', 'null'::jsonb) IS NOT DISTINCT FROM offer.applied_output
        ORDER BY r.created_at DESC, r.sid DESC
        LIMIT $7
    ) sample
) stats
