# SQLMongo User Guide

SQLMongo lets you explore MongoDB collections and run a supported, read-only subset of SQL against them.

## Start the app

You can use either the web app or the desktop app. Build and platform-specific installation instructions are in the [README](README.md).

For the web app, start the `sqlmongo` executable. By default, it serves the UI at <http://127.0.0.1:8080> and tries to connect to `mongodb://localhost:27017`. You can also pass a MongoDB URI when starting it:

```sh
sqlmongo --uri 'mongodb://localhost:27017' --db my_database
```

The app listens on the local machine by default. Avoid exposing it to an untrusted network: it handles your MongoDB credentials.

## Connect to MongoDB

1. On the connection screen, enter a MongoDB connection string, such as `mongodb://localhost:27017`.
2. Optionally enter a database name.
3. Choose **Connect once** to connect without saving the credentials, or enter a connection name and choose **Save to vault & connect**.
4. To change connections later, select **Connections** in the header.

Saved credentials use Windows Credential Manager on Windows and Secret Service on Linux. On Linux, a Secret Service provider, such as GNOME Keyring, must be available and unlocked in the same user session. macOS vault storage is not currently supported.

## Explore collections

- The left panel lists collections in the selected database. Use **refresh** to reload the list.
- Click a collection to expand sampled field names and types.
- Double-click a collection name to put a `SELECT *` query in the editor.
- Right-click a collection and choose **View data** to browse documents, or **Select query** to insert a starter query.
- Use the database selector in the header to switch databases.

## Run SQL

Write a query in the editor, then click **Run** or press **Ctrl+Enter**.

Examples:

```sql
SELECT name, country
FROM users
WHERE country = 'US'
ORDER BY name
LIMIT 20
```

```sql
SELECT u.name, COUNT(o._id) AS orders
FROM users u
LEFT JOIN orders o ON o.user_id = u._id
GROUP BY u.name
ORDER BY orders DESC
```

Use the **Browse**, **Join**, **Left join + group**, **3-way join**, **Dates**, **Array find**, **Array any**, and **Unnest** buttons for additional query examples.

SQLMongo translates supported SQL into MongoDB aggregation pipelines. Use **Show pipeline** to inspect the translation before or after running a query. The app is read-only: SQL writes are not supported.

Supported features include `SELECT`, filtering, expressions and functions, joins, grouping and aggregates, ordering, limits, common table expressions (CTEs), derived tables in `FROM`, and database/collection inspection commands such as `SHOW TABLES`, `SHOW DATABASES`, `DESCRIBE`, and `USE`. Recursive CTEs, `LATERAL` subqueries, aggregate-only derived queries, `UNION`, full joins, window functions, and writes are not supported. Use single quotes for string and date literals, backticks around unusual collection or field names, and qualify fields with a table alias when needed.

### CTEs and derived tables

Use a CTE (`WITH`) to name a query, or put a query directly in `FROM`/`JOIN`. Both forms are translated into nested MongoDB aggregation pipelines:

```sql
WITH recent_messages AS (
  SELECT meta.campaignLaunchData.campaignId AS campaignid
  FROM v2messages
  WHERE createdAt > '2026-12-23T00:00:00.141Z'
)
SELECT c.name, recent_messages.campaignid
FROM campaigns c
LEFT JOIN recent_messages ON recent_messages.campaignid = c._id
```

The equivalent derived-table form is:

```sql
SELECT c.name, sq.campaignid
FROM campaigns c
LEFT JOIN (
  SELECT meta.campaignLaunchData.campaignId AS campaignid
  FROM v2messages
  WHERE createdAt > '2026-12-23T00:00:00.141Z'
) AS sq ON sq.campaignid = c._id
```

Give each derived table an alias and explicitly name its output columns if you need to reference them outside the subquery. CTE column lists and derived-table alias column lists can rename output columns. Derived queries can use regular `SELECT` filters, grouping, ordering, and joins; their output is evaluated as part of the outer aggregation rather than stored as a temporary collection.

## Work with arrays of objects

Array fields can contain objects or scalar values. SQLMongo matches array elements by their content; it does not require knowing an element's numeric position.

For example, suppose `users.companies` contains:

```json
[
  { "name": "Google", "id": 21 },
  { "name": "Facebook", "id": 43 }
]
```

### Find the first matching element

Use `ARRAY_FIND(array_field, 'key', value)` to return the first matching element, or `NULL` when the field is missing, null, not an array, or has no match.

The result can be returned as a whole object in an expression, or a member can be requested as a fourth argument:

```sql
SELECT name,
       ARRAY_FIND(companies, 'name', 'Facebook', 'id') AS fb_id
FROM users
```

The fourth argument is the most reliable member-access form. A dotted access can also be used where the SQL parser recognizes it:

```sql
SELECT name,
       ARRAY_FIND(companies, 'name', 'Facebook').id AS fb_id
FROM users
```

Nested member names are available with the fourth argument's string syntax, for example `'address.city'`.

Duplicate matches return the first matching element only. Elements that are not objects or do not contain the key never match.

### Return all matching elements

Use `ARRAY_FILTER(array_field, 'key', value)` to return an array containing every matching element:

```sql
SELECT name,
       ARRAY_FILTER(companies, 'name', 'Facebook') AS facebook_companies
FROM users
```

The result is `[]` for missing, null, non-array, or unmatched fields.

### Filter parents by an element predicate

Use `ARRAY_ANY(array_field, predicate)` to keep parent rows that have at least one matching array element:

```sql
SELECT *
FROM users
WHERE ARRAY_ANY(companies, name = 'Facebook' AND id > 10)
```

Inside the predicate, bare field names refer to fields on the current array element, not fields on the parent document. Normal comparison, `IN`, `LIKE`, `BETWEEN`, and `IS NULL` expressions can be used. `ARRAY_ALL(array_field, predicate)` is also available for elements that must all satisfy the predicate.

Qualify the array field when a query has multiple tables:

```sql
SELECT u.name
FROM users u
JOIN orders o ON o.user_id = u._id
WHERE ARRAY_ANY(u.companies, name = 'Facebook')
```

`ARRAY_ANY` is safe for missing fields, null values, empty arrays, and non-array values. It never matches an element whose required key is missing.

## Expand arrays with UNNEST

Use `UNNEST` in `FROM` or a join to turn array elements into result rows:

```sql
SELECT u.name, c.name AS company, c.id
FROM users u
CROSS JOIN UNNEST(u.companies) AS c
WHERE c.name = 'Facebook'
```

For each array element, object fields are available under the UNNEST alias. For example, `c.name` and `c.id` read fields from the `c` element.

Use `LEFT JOIN UNNEST` to keep parent rows when the array is empty, missing, null, or not an array. The result has one `NULL`-valued unnest alias for that parent row:

```sql
SELECT u.name, c.name AS company
FROM users u
LEFT JOIN UNNEST(u.companies) AS c
```

Scalar arrays can also be unnested. Reference the alias itself as the scalar value:

```sql
SELECT u.name, t AS tag
FROM users u
CROSS JOIN UNNEST(u.tags) AS t
WHERE t = 'featured'
```

UNNEST aliases can be chained when arrays contain nested arrays:

```sql
SELECT u.name, c.name AS company, p.name AS project
FROM users u
CROSS JOIN UNNEST(u.companies) AS c
CROSS JOIN UNNEST(c.projects) AS p
```

Filters on the base table can be written in `WHERE`; filters on the UNNEST alias remain after array expansion. Aggregates after UNNEST count or sum expanded elements rather than original parent documents.

## Read and export results

- Query results appear in the **results** tab. Select the maximum row count from the toolbar; results may be truncated at that limit.
- Click a cell to inspect its full value.
- Use **CSV** or **JSON** beside the result summary to download query results.
- In **View data**, use the page controls to move between documents and change the page size.
- The **pipeline** tab shows the MongoDB aggregation pipeline. The **history** tab lets you revisit recent queries.

## Optional demo data

Start the app with `--seed` to load demo collections into the `demo` database. Seeding drops and recreates the `users`, `products`, `orders`, and `order_items` collections in the selected database, so do not use it on a database containing data you need to keep:

```sh
sqlmongo --seed
```

For example, `sqlmongo --uri 'mongodb://localhost:27017' --seed --seed-db demo` selects a MongoDB server and database explicitly. See `sqlmongo --help` for the available startup options.
