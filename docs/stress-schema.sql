-- A PostgreSQL database with thousands of objects, for the schema tree's stress test:
--   createdb sag_stress && psql -d sag_stress -f docs/stress-schema.sql
--   SAG_STRESS_PG=127.0.0.1:5432:$USER:sag_stress cargo test -p sagittarion --release big_schema_tree -- --nocapture
-- Each statement runs in its own transaction (psql \gexec), so lock limits are never hit.
create schema app;
create schema reporting;
select format('create table app.t_%s (id bigint primary key, account_id bigint, name text, status text, amount numeric(12,2), created_at timestamptz default now())', lpad(i::text, 5, '0')) from generate_series(1,5000) i \gexec
select format('create index t_%s_account_idx on app.t_%s (account_id)', lpad(i::text, 5, '0'), lpad(i::text, 5, '0')) from generate_series(1,5000) i \gexec
select format('create view app.v_%s as select id, name, amount from app.t_%s where status = %L', lpad(i::text, 5, '0'), lpad(i::text, 5, '0'), 'open') from generate_series(1,2000) i \gexec
select format($f$create function app.fn_%s(p_account bigint, p_since timestamptz default now() - interval '30 days')
returns table(id bigint, total numeric)
language plpgsql stable as $body$
begin
  -- Totals per account since a date.
  return query
    select t.id, sum(t.amount)
    from app.t_%s t
    where t.account_id = p_account and t.created_at >= p_since
    group by t.id;
end;
$body$$f$, lpad(i::text, 5, '0'), lpad(((i - 1) % 5000 + 1)::text, 5, '0')) from generate_series(1,3000) i \gexec
select format($f$create procedure app.proc_%s(p_id bigint) language plpgsql as $body$
begin
  update app.t_%s set status = 'closed' where id = p_id;
end;
$body$$f$, lpad(i::text, 5, '0'), lpad(i::text, 5, '0')) from generate_series(1,800) i \gexec
create function app.touch_row() returns trigger language plpgsql as $body$ begin new.created_at := now(); return new; end; $body$;
select format('create trigger t_%s_touch before update on app.t_%s for each row execute function app.touch_row()', lpad(i::text, 5, '0'), lpad(i::text, 5, '0')) from generate_series(1,1500) i \gexec
select format('create table reporting.daily_%s (day date primary key, orders int, revenue numeric)', lpad(i::text, 4, '0')) from generate_series(1,400) i \gexec
