-- Generate identifier-only anti-joins using PostgreSQL's own %I quoting.
-- MATCH SIMPLE skips any NULL component; FULL skips only all-NULL tuples.
SELECT format('SELECT EXISTS(SELECT 1 FROM %I.%I AS c WHERE (%s) AND NOT EXISTS (SELECT 1 FROM %I.%I AS p WHERE %s))',
 n.nspname, child.relname,
 string_agg(format('c.%I IS NOT NULL',ca.attname),
   CASE WHEN f.confmatchtype='f' THEN ' OR ' ELSE ' AND ' END ORDER BY pair.pos),
 pn.nspname,parent.relname,
 string_agg(format('p.%I = c.%I',pa.attname,ca.attname),' AND ' ORDER BY pair.pos))
FROM pg_constraint f
JOIN pg_class child ON child.oid=f.conrelid
JOIN pg_namespace n ON n.oid=child.relnamespace
JOIN pg_class parent ON parent.oid=f.confrelid
JOIN pg_namespace pn ON pn.oid=parent.relnamespace
CROSS JOIN LATERAL unnest(f.conkey,f.confkey) WITH ORDINALITY pair(c,p,pos)
JOIN pg_attribute ca ON ca.attrelid=child.oid AND ca.attnum=pair.c
JOIN pg_attribute pa ON pa.attrelid=parent.oid AND pa.attnum=pair.p
WHERE f.contype='f' AND n.nspname=$1 AND f.conparentid=0
GROUP BY f.oid,n.nspname,child.relname,pn.nspname,parent.relname
