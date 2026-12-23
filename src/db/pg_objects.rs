//! What a PostgreSQL database holds, and the description of each thing in it.

use anyhow::{Result, bail};
use futures::try_join;

use super::pg::{Pg, ident, literal, target};
use super::{Body, Class, Object, Rows, Section, sections};

/// The query numbers the classes by their place in here.
const CLASSES: [Class; 7] = [
    Class::Table,
    Class::View,
    Class::MaterializedView,
    Class::Function,
    Class::Enum,
    Class::Type,
    Class::Sequence,
];

fn text(title: &'static str, text: String) -> Section {
    Section { title, body: Body::Text(text) }
}

impl Pg {
    pub async fn columns(&self) -> Result<Rows> {
        let rows = self
            .query_all::<4>(
                "SELECT n.nspname, c.relname, a.attname,
                        pg_catalog.format_type(a.atttypid, a.atttypmod)
                 FROM pg_catalog.pg_attribute a
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE a.attnum > 0 AND NOT a.attisdropped AND NOT c.relispartition
                   AND c.relkind IN ('r', 'p', 'f', 'v', 'm')
                 ORDER BY n.nspname, c.relname, a.attnum",
            )
            .await?;
        let rows = rows.into_iter().map(|row| row.map(Some).to_vec()).collect();
        Ok(Rows { rows, ..Default::default() })
    }

    pub async fn objects(&self) -> Result<Vec<Object>> {
        // Functions and types of the system schemas are left out: thousands that nobody looks for.
        // The kind of a function is read through JSON because servers before 11 do not have it.
        let rows = self
            .query_all(
                "SELECT * FROM (
                   SELECT n.nspname AS schema, c.relname AS name,
                          CASE c.relkind WHEN 'v' THEN 1 WHEN 'm' THEN 2 WHEN 'S' THEN 6 ELSE 0 END
                            AS class, '' AS detail, '' AS id
                   FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                   WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm', 'S') AND NOT c.relispartition
                   UNION ALL
                   SELECT n.nspname, p.proname, 3,
                          '(' || pg_catalog.pg_get_function_identity_arguments(p.oid) || ')'
                            || CASE to_jsonb(p) ->> 'prokind' WHEN 'p' THEN ' procedure'
                               WHEN 'a' THEN ' aggregate' ELSE '' END, p.oid::text
                   FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
                   WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
                   UNION ALL
                   SELECT n.nspname, t.typname, CASE t.typtype WHEN 'e' THEN 4 ELSE 5 END, '', ''
                   FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
                   LEFT JOIN pg_catalog.pg_class c ON c.oid = t.typrelid
                   WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
                     AND (t.typtype IN ('e', 'd', 'r') OR c.relkind = 'c')
                 ) o
                 WHERE schema NOT LIKE 'pg\\_toast%' AND schema NOT LIKE 'pg\\_temp%'
                 ORDER BY schema IN ('pg_catalog', 'information_schema'), schema <> 'public',
                          schema, class, name, detail",
            )
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|[schema, name, class, detail, id]| {
                let class = *CLASSES.get(class.parse::<usize>().ok()?)?;
                Some(Object { schema, name, class, detail, id })
            })
            .collect())
    }

    pub async fn inspect(&self, object: &Object) -> Result<Vec<Section>> {
        match object.class {
            Class::Function => self.inspect_function(object).await,
            Class::Enum | Class::Type => self.inspect_type(object).await,
            Class::Sequence => self.inspect_sequence(object).await,
            _ => self.inspect_table(object).await,
        }
    }

    async fn inspect_table(&self, object: &Object) -> Result<Vec<Section>> {
        let oid = format!("{}::regclass", literal(&target(&object.table())));
        let list = async |sql: String| self.run(&sql, false, usize::MAX).await;
        // The connection sends these without waiting for each answer.
        let (columns, constraints, foreign, referenced, indexes, triggers, partitions, properties) = try_join!(
            list(format!(
                "SELECT a.attname AS column, format_type(a.atttypid, a.atttypmod) AS type,
                        CASE WHEN a.attnotnull THEN 'yes' ELSE '' END AS not_null,
                        CASE WHEN a.attnum = ANY (i.indkey) THEN 'yes' ELSE '' END AS key,
                        {CLAUSE} AS default,
                        COALESCE(col_description(a.attrelid, a.attnum), '') AS comment
                 FROM pg_attribute a
                 LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                 LEFT JOIN pg_index i ON i.indrelid = a.attrelid AND i.indisprimary
                 WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped
                 ORDER BY a.attnum"
            )),
            list(format!(
                "SELECT conname AS constraint,
                        CASE contype WHEN 'p' THEN 'primary key' WHEN 'u' THEN 'unique'
                             WHEN 'c' THEN 'check' ELSE 'exclude' END AS type,
                        pg_get_constraintdef(oid, true) AS definition
                 FROM pg_constraint WHERE conrelid = {oid} AND contype IN ('p', 'u', 'c', 'x')
                 ORDER BY contype <> 'p', conname"
            )),
            list(format!(
                "SELECT conname AS foreign_key, confrelid::regclass AS points_to,
                        pg_get_constraintdef(oid, true) AS definition
                 FROM pg_constraint WHERE conrelid = {oid} AND contype = 'f' ORDER BY conname"
            )),
            list(format!(
                "SELECT conrelid::regclass AS from_table, conname AS foreign_key,
                        pg_get_constraintdef(oid, true) AS definition
                 FROM pg_constraint WHERE confrelid = {oid} AND contype = 'f' ORDER BY 1, 2"
            )),
            list(format!(
                "SELECT c.relname AS index,
                        CASE WHEN i.indisprimary THEN 'primary' WHEN i.indisunique THEN 'unique'
                             ELSE '' END AS type,
                        pg_size_pretty(pg_relation_size(c.oid)) AS size,
                        pg_get_indexdef(c.oid) AS definition
                 FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
                 WHERE i.indrelid = {oid} ORDER BY NOT i.indisprimary, 1"
            )),
            list(format!(
                "SELECT tgname AS trigger, CASE tgenabled WHEN 'D' THEN 'no' ELSE 'yes' END AS enabled,
                        pg_get_triggerdef(oid, true) AS definition
                 FROM pg_trigger WHERE tgrelid = {oid} AND NOT tgisinternal ORDER BY 1"
            )),
            list(format!(
                "SELECT c.oid::regclass AS partition, pg_get_expr(c.relpartbound, c.oid) AS bounds
                 FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
                 WHERE i.inhparent = {oid} ORDER BY 1"
            )),
            list(format!(
                "SELECT p.* FROM pg_class c, LATERAL (VALUES
                     ('Owner', pg_get_userbyid(c.relowner)::text),
                     ('Rows (estimate)', CASE WHEN c.reltuples >= 0 AND c.relkind <> 'v'
                                              THEN c.reltuples::bigint::text END),
                     ('Size with indexes', CASE WHEN c.relkind IN ('r', 'm')
                                                THEN pg_size_pretty(pg_total_relation_size(c.oid)) END),
                     ('Partitioned by', CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END),
                     ('Row security', CASE WHEN c.relrowsecurity THEN 'on' END),
                     ('Comment', obj_description(c.oid, 'pg_class'))) p (property, value)
                 WHERE c.oid = {oid} AND p.value IS NOT NULL"
            )),
        )?;
        let ddl = self.table_ddl(object, &oid).await?;
        let mut out = sections([
            ("Columns", columns),
            ("Constraints", constraints),
            ("Foreign keys", foreign),
            ("Referenced by", referenced),
            ("Indexes", indexes),
            ("Triggers", triggers),
            ("Partitions", partitions),
            ("Properties", properties),
        ]);
        out.push(text("DDL", ddl));
        Ok(out)
    }

    /// PostgreSQL can print the DDL of everything but tables, so those are put together here.
    // shortcut: leaves out storage options, collations and grants, use pg_dump for an exact copy.
    async fn table_ddl(&self, object: &Object, oid: &str) -> Result<String> {
        let name = target(&object.table());
        let head = format!(
            "SELECT relkind, relpersistence, CASE WHEN relkind IN ('v', 'm')
                        THEN pg_get_viewdef(oid, true) END,
                    CASE relkind WHEN 'p' THEN ' PARTITION BY ' || pg_get_partkeydef(oid)
                         WHEN 'f' THEN (SELECT ' SERVER ' || quote_ident(s.srvname)
                             FROM pg_foreign_table f JOIN pg_foreign_server s ON s.oid = f.ftserver
                             WHERE f.ftrelid = c.oid) END
             FROM pg_class c WHERE oid = {oid}"
        );
        let columns = format!(
            "SELECT quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod)
                    || CASE WHEN d.adbin IS NOT NULL AND a.attgenerated = '' THEN ' DEFAULT ' ELSE ' ' END
                    || {CLAUSE} || CASE WHEN a.attnotnull THEN ' NOT NULL' ELSE '' END
             FROM pg_attribute a
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped
             UNION ALL
             SELECT * FROM (
               SELECT 'CONSTRAINT ' || quote_ident(conname) || ' ' || pg_get_constraintdef(oid, true)
               FROM pg_constraint WHERE conrelid = {oid} AND contype IN ('p', 'u', 'c', 'x', 'f')
               ORDER BY position(contype::text IN 'pucxf'), conname) c"
        );
        let after = format!(
            "SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i WHERE i.indrelid = {oid}
               AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid
                               AND c.conrelid = i.indrelid)
             UNION ALL
             SELECT pg_get_triggerdef(oid, true) FROM pg_trigger
             WHERE tgrelid = {oid} AND NOT tgisinternal
             UNION ALL
             SELECT 'COMMENT ON ' || CASE WHEN d.objsubid > 0
                      THEN 'COLUMN ' || {name} || '.' || quote_ident(a.attname)
                      ELSE CASE c.relkind WHEN 'v' THEN 'VIEW ' WHEN 'm' THEN 'MATERIALIZED VIEW '
                             WHEN 'f' THEN 'FOREIGN TABLE ' ELSE 'TABLE ' END || {name} END
                    || ' IS ' || quote_literal(d.description)
             FROM pg_description d JOIN pg_class c ON c.oid = d.objoid
             LEFT JOIN pg_attribute a ON a.attrelid = d.objoid AND a.attnum = d.objsubid
             WHERE d.objoid = {oid} AND d.classoid = 'pg_class'::regclass",
            name = literal(&name),
        );
        let (head, lines, after) = try_join!(
            self.query_all(&head),
            self.query_all::<1>(&columns),
            self.query_all::<1>(&after),
        )?;
        let Some([kind, persistence, view, tail]) = head.into_iter().next() else {
            bail!("{name} was not found");
        };
        let mut ddl = match &*kind {
            "v" => format!("CREATE OR REPLACE VIEW {name} AS\n{view}"),
            "m" => format!("CREATE MATERIALIZED VIEW {name} AS\n{view}"),
            _ => {
                let what = match (&*kind, &*persistence) {
                    ("f", _) => "FOREIGN TABLE",
                    (_, "u") => "UNLOGGED TABLE",
                    _ => "TABLE",
                };
                let lines: Vec<_> =
                    lines.iter().map(|[line]| format!("    {}", line.trim_end())).collect();
                format!("CREATE {what} {name} (\n{}\n){tail};", lines.join(",\n"))
            }
        };
        for [line] in after {
            ddl += &format!("\n\n{line};");
        }
        Ok(ddl)
    }

    async fn inspect_function(&self, object: &Object) -> Result<Vec<Section>> {
        // The id is a number that came from the server.
        let id = object.id.parse::<u32>()?;
        let definition = format!(
            "SELECT CASE WHEN to_jsonb(p) ->> 'prokind' = 'a' THEN '' ELSE pg_get_functiondef(p.oid) END
             FROM pg_proc p WHERE p.oid = {id}"
        );
        let properties = format!(
            "SELECT v.* FROM pg_proc p JOIN pg_language l ON l.oid = p.prolang
             LEFT JOIN pg_aggregate a ON a.aggfnoid = p.oid, LATERAL (VALUES
                 ('Arguments', pg_get_function_arguments(p.oid)),
                 ('Returns', pg_get_function_result(p.oid)),
                 ('Language', l.lanname::text),
                 ('Volatility', CASE p.provolatile WHEN 'i' THEN 'immutable' WHEN 's' THEN 'stable'
                                     ELSE 'volatile' END),
                 ('Runs as', CASE WHEN p.prosecdef THEN 'owner' ELSE 'caller' END),
                 ('State function', a.aggtransfn::regproc::text),
                 ('State type', format_type(a.aggtranstype, NULL)),
                 ('Final function', CASE WHEN a.aggfinalfn <> 0 THEN a.aggfinalfn::regproc::text END),
                 ('Owner', pg_get_userbyid(p.proowner)::text),
                 ('Comment', obj_description(p.oid, 'pg_proc'))) v (property, value)
             WHERE p.oid = {id} AND v.value <> ''"
        );
        let (definition, properties) =
            try_join!(self.query_all(&definition), self.run(&properties, false, usize::MAX))?;
        let Some([definition]) = definition.into_iter().next() else {
            bail!("{} was not found. Reload the connection.", object.name);
        };
        let mut out = sections([("Properties", properties)]);
        if !definition.is_empty() {
            out.insert(0, text("Definition", definition));
        }
        Ok(out)
    }

    async fn inspect_type(&self, object: &Object) -> Result<Vec<Section>> {
        let name = target(&object.table());
        let oid = format!("{}::regtype", literal(&name));
        let values = format!(
            "SELECT enumlabel AS value FROM pg_enum WHERE enumtypid = {oid} ORDER BY enumsortorder"
        );
        let fields = format!(
            "SELECT a.attname AS field, format_type(a.atttypid, a.atttypmod) AS type
             FROM pg_type t JOIN pg_attribute a ON a.attrelid = t.typrelid
             WHERE t.oid = {oid} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        );
        let used = format!(
            "SELECT a.attrelid::regclass AS table, a.attname AS column
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
             JOIN pg_type t ON t.oid = a.atttypid
             WHERE {oid} IN (t.oid, t.typelem) AND c.relkind IN ('r', 'p', 'f', 'v', 'm')
               AND a.attnum > 0 AND NOT a.attisdropped ORDER BY 1, 2"
        );
        let ddl = format!(
            "SELECT CASE t.typtype
               WHEN 'e' THEN 'CREATE TYPE ' || {name} || ' AS ENUM (' || (
                 SELECT string_agg(quote_literal(enumlabel), ', ' ORDER BY enumsortorder)
                 FROM pg_enum WHERE enumtypid = t.oid) || ')'
               WHEN 'c' THEN 'CREATE TYPE ' || {name} || ' AS (' || (
                 SELECT string_agg(quote_ident(attname) || ' ' || format_type(atttypid, atttypmod),
                                   ', ' ORDER BY attnum)
                 FROM pg_attribute WHERE attrelid = t.typrelid AND attnum > 0 AND NOT attisdropped) || ')'
               WHEN 'r' THEN 'CREATE TYPE ' || {name} || ' AS RANGE (SUBTYPE = ' || (
                 SELECT format_type(rngsubtype, NULL) FROM pg_range WHERE rngtypid = t.oid) || ')'
               ELSE 'CREATE DOMAIN ' || {name} || ' AS ' || format_type(t.typbasetype, t.typtypmod)
                 || COALESCE(' DEFAULT ' || t.typdefault, '')
                 || CASE WHEN t.typnotnull THEN ' NOT NULL' ELSE '' END
                 || COALESCE((SELECT string_agg(' CONSTRAINT ' || quote_ident(conname) || ' '
                                                || pg_get_constraintdef(oid, true), '')
                              FROM pg_constraint WHERE contypid = t.oid AND contype <> 'n'), '')
             END || ';' FROM pg_type t WHERE t.oid = {oid}",
            name = literal(&name),
        );
        let (values, fields, used, ddl) = try_join!(
            self.run(&values, false, usize::MAX),
            self.run(&fields, false, usize::MAX),
            self.run(&used, false, usize::MAX),
            self.query_all::<1>(&ddl),
        )?;
        let mut out = sections([("Values", values), ("Fields", fields), ("Used by", used)]);
        out.push(text("DDL", ddl.into_iter().flatten().collect()));
        Ok(out)
    }

    async fn inspect_sequence(&self, object: &Object) -> Result<Vec<Section>> {
        let (schema, name) = (literal(&object.schema), literal(&object.name));
        let of = format!("FROM pg_sequences s WHERE schemaname = {schema} AND sequencename = {name}");
        let properties = format!(
            "SELECT v.* FROM (SELECT * {of}) s, LATERAL (VALUES
                 ('Last value', COALESCE(last_value::text, 'not used yet')),
                 ('Type', data_type::text), ('Start', start_value::text),
                 ('Increment', increment_by::text), ('Minimum', min_value::text),
                 ('Maximum', max_value::text), ('Cycles', CASE WHEN cycle THEN 'yes' ELSE 'no' END),
                 ('Cache', cache_size::text)) v (property, value)"
        );
        let ddl = format!(
            "SELECT format(E'CREATE SEQUENCE %s AS %s\\n    START %s INCREMENT %s\\n    MINVALUE %s '
                           'MAXVALUE %s\\n    CACHE %s%s;', {}, data_type, start_value, increment_by,
                           min_value, max_value, cache_size, CASE WHEN cycle THEN ' CYCLE' ELSE '' END)
             {of}",
            literal(&format!("{}.{}", ident(&object.schema), ident(&object.name))),
        );
        let (properties, ddl) =
            try_join!(self.run(&properties, false, usize::MAX), self.query_all::<1>(&ddl))?;
        let mut out = sections([("Properties", properties)]);
        out.push(text("DDL", ddl.into_iter().flatten().collect()));
        Ok(out)
    }
}

/// Where a column gets its value from when none is given.
const CLAUSE: &str = "CASE WHEN a.attidentity = 'a' THEN 'GENERATED ALWAYS AS IDENTITY'
    WHEN a.attidentity = 'd' THEN 'GENERATED BY DEFAULT AS IDENTITY'
    WHEN a.attgenerated <> '' THEN 'GENERATED ALWAYS AS (' || pg_get_expr(d.adbin, d.adrelid) || ')'
        || CASE a.attgenerated WHEN 's' THEN ' STORED' ELSE ' VIRTUAL' END
    ELSE COALESCE(pg_get_expr(d.adbin, d.adrelid), '') END";
