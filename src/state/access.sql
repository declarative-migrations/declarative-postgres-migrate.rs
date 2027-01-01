-- Role capabilities and memberships are cluster-wide. Object ownership and
-- explicit ACLs are restricted to the selected namespace. Never read passwords.
WITH entries AS (
 SELECT json_build_array('role',rolname,rolsuper,rolinherit,rolcreaterole,
    rolcreatedb,rolcanlogin,rolreplication,rolbypassrls,rolconnlimit,rolvaliduntil)::text AS v FROM pg_roles
 UNION ALL SELECT json_build_array('member',pg_get_userbyid(roleid),
    pg_get_userbyid(member),pg_get_userbyid(grantor),admin_option,
    to_jsonb(m)->'inherit_option',to_jsonb(m)->'set_option')::text FROM pg_auth_members m
 UNION ALL SELECT json_build_array('schema',nspname,pg_get_userbyid(nspowner),nspacl)::text
    FROM pg_namespace WHERE nspname=$1
 UNION ALL SELECT json_build_array('relation',c.relname,pg_get_userbyid(relowner),relacl)::text
    FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
    WHERE n.nspname=$1 AND c.relkind IN ('r','p','v','m','S','f')
 UNION ALL SELECT json_build_array('column',c.relname,a.attname,attacl)::text
    FROM pg_attribute a JOIN pg_class c ON c.oid=a.attrelid
    JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND attacl IS NOT NULL
 UNION ALL SELECT json_build_array('routine',p.proname,pg_get_function_identity_arguments(p.oid),
    pg_get_userbyid(proowner),proacl)::text FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname=$1
 UNION ALL SELECT json_build_array('type',t.typname,pg_get_userbyid(typowner),typacl)::text
    FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace WHERE n.nspname=$1
 UNION ALL SELECT json_build_array('default',pg_get_userbyid(defaclrole),defaclobjtype,n.nspname,defaclacl)::text
    FROM pg_default_acl d LEFT JOIN pg_namespace n ON n.oid=d.defaclnamespace WHERE n.nspname=$1 OR defaclnamespace=0
) SELECT v FROM entries ORDER BY v COLLATE "C"
