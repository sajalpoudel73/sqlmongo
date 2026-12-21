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

Use the **Browse**, **Join**, **Left join + group**, **3-way join**, and **Dates** buttons for additional query examples.

SQLMongo translates supported SQL into MongoDB aggregation pipelines. Use **Show pipeline** to inspect the translation before or after running a query. The app is read-only: SQL writes are not supported.

Supported features include `SELECT`, filtering, expressions and functions, joins, grouping and aggregates, ordering, limits, and database/collection inspection commands such as `SHOW TABLES`, `SHOW DATABASES`, `DESCRIBE`, and `USE`. Subqueries, `UNION`, full joins, window functions, and writes are not supported. Use backticks around unusual collection or field names, and qualify fields with a table alias when needed.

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
