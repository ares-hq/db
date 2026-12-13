-- Once the site reads pipeline_status and the Python publisher is gone.
begin;
drop table public.oracle_pipeline_status;
notify pgrst, 'reload schema';
commit;
