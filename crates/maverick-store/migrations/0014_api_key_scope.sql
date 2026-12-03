-- class: online-safe
-- tables: api_keys
--
-- API key scopes (spec v1.1 §4.1 and §13, D53). A `read` key may call every
-- GET /v1/* endpoint and the MCP tools get_policy and list_models; anything else
-- answers 403 insufficient_scope. Every existing key becomes `full`, so it keeps
-- the access it had, and an older release that inserts a key without a scope
-- gets `full` too.

alter table api_keys
  add column scope text not null default 'full'
    check (scope in ('full', 'read'));
