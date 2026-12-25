import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import CodeMirror from '@uiw/react-codemirror'
import { sql, MySQL } from '@codemirror/lang-sql'
import { Prec } from '@codemirror/state'
import { keymap, EditorView } from '@codemirror/view'
import { api, ApiErr, Cell, Coll, Field, Result, SavedConnection, Status, TablePage } from './api'
import Grid, { show } from './Grid'

const EXAMPLES = [
  ['Browse', 'SELECT *\nFROM users\nLIMIT 50'],
  ['Join', "SELECT u.name, u.country, o.status, o.total\nFROM users u\nJOIN orders o ON o._id IS NOT NULL AND o.user_id = u._id\nWHERE o.status = 'paid'\nORDER BY o.total DESC\nLIMIT 25"],
  ['Left join + group', 'SELECT u.name, COUNT(o._id) AS orders, SUM(o.total) AS spent\nFROM users u\nLEFT JOIN orders o ON o.user_id = u._id\nGROUP BY u.name\nORDER BY spent DESC'],
  ['3-way join', 'SELECT p.category, COUNT(*) AS lines, SUM(i.qty * i.unit_price) AS revenue\nFROM orders o\nJOIN order_items i ON i.order_id = o._id\nJOIN products p ON p.sku IS NOT NULL AND p._id = i.product_id\nWHERE o.status <> \'cancelled\'\nGROUP BY p.category\nHAVING revenue > 100\nORDER BY revenue DESC'],
  ['Dates', "SELECT YEAR(created_at) AS y, MONTH(created_at) AS m, COUNT(*) AS n\nFROM orders\nWHERE created_at >= '2024-03-01'\nGROUP BY y, m\nORDER BY y, m"],
  ['Array find', "SELECT name, ARRAY_FIND(companies,'name','Facebook').id AS fb_id\nFROM users"],
  ['Array any', "SELECT * FROM users\nWHERE ARRAY_ANY(companies, name = 'Facebook' AND id > 10)"],
  ['Unnest', "SELECT u.name, c.name AS company, c.id\nFROM users u\nCROSS JOIN UNNEST(u.companies) AS c\nWHERE c.name = 'Facebook'"],
]

type Hist = { sql: string; at: number; ok: boolean }
const load = <T,>(k: string, d: T): T => { try { return JSON.parse(localStorage.getItem(k) || '') as T } catch { return d } }

function csvOf(r: Result) {
  const esc = (v: Cell) => { const s = v === null ? '' : typeof v === 'object' ? JSON.stringify(v) : String(v); return /[",\n\r]/.test(s) ? '"' + s.replace(/"/g, '""') + '"' : s }
  return [r.columns.map(esc).join(','), ...r.rows.map((x) => x.map(esc).join(','))].join('\n')
}
function download(name: string, text: string, type: string) {
  const a = document.createElement('a')
  a.href = URL.createObjectURL(new Blob([text], { type }))
  a.download = name
  a.click()
  URL.revokeObjectURL(a.href)
}

function selectQuery(collection: string) {
  const table = /^[A-Za-z_][A-Za-z0-9_]*$/.test(collection) ? collection : `\`${collection.replace(/`/g, '``')}\``
  return `SELECT *\nFROM ${table}\nLIMIT 100`
}

export default function App() {
  const [status, setStatus] = useState<Status | null>(null)
  const [colls, setColls] = useState<Coll[]>([])
  const [schemaError, setSchemaError] = useState('')
  const [schemaLoading, setSchemaLoading] = useState(false)
  const [fields, setFields] = useState<Record<string, Field[]>>({})
  const [open, setOpen] = useState<Record<string, boolean>>({})
  const [text, setText] = useState(() => localStorage.getItem('sql') || EXAMPLES[0][1])
  const [result, setResult] = useState<Result | null>(null)
  const [err, setErr] = useState<ApiErr | null>(null)
  const [running, setRunning] = useState(false)
  const [tab, setTab] = useState<'results' | 'pipeline' | 'history'>('results')
  const [maxRows, setMaxRows] = useState(() => Number(localStorage.getItem('maxRows')) || 1000)
  const [hist, setHist] = useState<Hist[]>(() => load('hist', []))
  const [cell, setCell] = useState<{ v: Cell | undefined; col: string } | null>(null)
  const [pipeline, setPipeline] = useState<string | null>(null)
  const [uri, setUri] = useState('')
  const [dbName, setDbName] = useState('')
  const [connectionName, setConnectionName] = useState('')
  const [savedConnections, setSavedConnections] = useState<SavedConnection[]>([])
  const [showConnectionSelector, setShowConnectionSelector] = useState(true)
  const [connErr, setConnErr] = useState('')
  const [connecting, setConnecting] = useState(false)
  const [tableData, setTableData] = useState<TablePage | null>(null)
  const [selectedTableName, setSelectedTableName] = useState<string | null>(null)
  const [tablePageSize, setTablePageSize] = useState(100)
  const [tableLoading, setTableLoading] = useState(false)
  const [dataMode, setDataMode] = useState<'query' | 'table'>('query')
  const [contextMenu, setContextMenu] = useState<{ collection: string; x: number; y: number } | null>(null)
  const abort = useRef<AbortController | null>(null)
  const schemaRequest = useRef(0)
  const textRef = useRef(text)
  textRef.current = text

  const refreshSchema = useCallback(async () => {
    const request = ++schemaRequest.current
    setSchemaLoading(true)
    setSchemaError('')
    try {
      const s = await api.schema()
      if (request !== schemaRequest.current) return
      setColls(s.collections)
      setFields({})
    } catch (e) {
      if (request === schemaRequest.current) {
        setColls([])
        setFields({})
        setSchemaError((e as Error).message)
      }
    } finally {
      if (request === schemaRequest.current) setSchemaLoading(false)
    }
  }, [])
  const invalidateSchema = () => {
    schemaRequest.current += 1
    setSchemaLoading(false)
  }

  useEffect(() => {
    localStorage.removeItem('uri')
    api.status().then((s) => {
      setStatus(s)
      if (!uri) {
        const safeDefault = s.defaultUri || ''
        setUri(safeDefault.includes('***@') ? '' : safeDefault || 'mongodb://localhost:27017')
      }
    }).catch((e) => setConnErr((e as Error).message))
    api.connections().then((data) => setSavedConnections(data.connections)).catch((e) => setConnErr((e as Error).message))
  }, [])// eslint-disable-line

  const connect = async () => {
    invalidateSchema()
    setConnecting(true); setConnErr('')
    try {
      const s = await api.connect(uri, dbName || undefined)
      setStatus(s); setShowConnectionSelector(false); setUri(''); await refreshSchema()
    } catch (e) { setConnErr((e as Error).message) } finally { setConnecting(false) }
  }
  const saveAndConnect = async () => {
    invalidateSchema()
    setConnecting(true); setConnErr('')
    try {
      const { connection } = await api.saveConnection(connectionName, uri, dbName || undefined)
      const data = await api.connections()
      setSavedConnections(data.connections)
      const s = await api.connectSaved(connection.id)
      setStatus(s); setShowConnectionSelector(false); setUri(''); await refreshSchema()
    } catch (e) { setConnErr((e as Error).message) } finally { setConnecting(false) }
  }
  const connectSaved = async (item: SavedConnection) => {
    invalidateSchema()
    setConnecting(true); setConnErr('')
    try {
      const s = await api.connectSaved(item.id)
      setStatus(s); setShowConnectionSelector(false); setUri(''); await refreshSchema()
    } catch (e) { setConnErr((e as Error).message) } finally { setConnecting(false) }
  }
  const deleteSaved = async (item: SavedConnection) => {
    if (!window.confirm(`Delete the saved connection "${item.name}"?`)) return
    setConnErr('')
    try {
      await api.deleteConnection(item.id)
      setSavedConnections((current) => current.filter((connection) => connection.id !== item.id))
    } catch (e) { setConnErr((e as Error).message) }
  }
  const continueCurrentConnection = async () => {
    setShowConnectionSelector(false)
    setConnErr('')
    await refreshSchema()
  }
  const selectCollection = (collection: string) => {
    const query = selectQuery(collection)
    setText(query)
    localStorage.setItem('sql', query)
    setDataMode('query')
    setTab('results')
    setContextMenu(null)
  }
  const browseTable = async (collection: string, page = 0, pageSize = tablePageSize) => {
    setTableLoading(true); setErr(null); setCell(null); setSelectedTableName(collection)
    setDataMode('table'); setTab('results')
    try {
      const data = await api.table(collection, page, pageSize)
      setTableData(data)
    } catch (e) { setErr(e as ApiErr); setDataMode('table'); setTab('results') } finally { setTableLoading(false) }
  }
  const switchDb = async (d: string) => {
    invalidateSchema()
    const s = await api.useDb(d); setStatus(s); setResult(null); setTableData(null); setSelectedTableName(null); await refreshSchema()
  }

  const run = useCallback(async () => {
    const q = textRef.current
    abort.current?.abort()
    const ac = new AbortController(); abort.current = ac
    setRunning(true); setErr(null); setCell(null); setDataMode('query')
    try {
      const r = await api.query(q, maxRows, ac.signal)
      setResult(r); setPipeline(r.pipeline); setTab('results')
      setHist((h) => { const n = [{ sql: q, at: Date.now(), ok: true }, ...h.filter((x) => x.sql !== q)].slice(0, 50); localStorage.setItem('hist', JSON.stringify(n)); return n })
      if (/^\s*use\s/i.test(q)) { api.status().then(setStatus); refreshSchema() }
    } catch (e) {
      if ((e as Error).name === 'AbortError') return
      setErr(e as ApiErr); setTab('results')
      setHist((h) => { const n = [{ sql: q, at: Date.now(), ok: false }, ...h.filter((x) => x.sql !== q)].slice(0, 50); localStorage.setItem('hist', JSON.stringify(n)); return n })
    } finally { setRunning(false) }
  }, [maxRows, refreshSchema])
  const runRef = useRef(run); runRef.current = run

  const translate = async () => {
    setErr(null)
    try { const t = await api.translate(text); setPipeline(t.pipeline); setTab('pipeline') } catch (e) { setErr(e as ApiErr); setTab('results') }
  }

  const schemaForEditor = useMemo(() => Object.fromEntries(colls.map((c) => [c.name, (fields[c.name] || []).map((f) => f.name)])), [colls, fields])
  const ext = useMemo(() => [
    sql({ dialect: MySQL, schema: schemaForEditor, upperCaseKeywords: true }),
    Prec.highest(keymap.of([{ key: 'Mod-Enter', run: () => { runRef.current(); return true } }])),
    EditorView.lineWrapping,
  ], [schemaForEditor])

  const toggle = async (name: string) => {
    setOpen((o) => ({ ...o, [name]: !o[name] }))
    if (!fields[name]) {
      const request = schemaRequest.current
      const f = await api.fields(name)
      if (request === schemaRequest.current) setFields((p) => ({ ...p, [name]: f.fields }))
    }
  }

  if (!status) return <div className="center muted">Loading…</div>

  if (!status.connected || showConnectionSelector) {
    return (
      <div className="center connection-screen">
        <div className="card connect connection-selector">
          <h1>Select a connection</h1>
          <p className="muted">Choose a saved connection to open the SQL workspace, or add a new one.</p>
          {status.connected && <>
            <label>Current session</label>
            <button className="connection-option" onClick={continueCurrentConnection}>
              <b>Continue with current connection</b>
              <span className="muted small">{status.database}</span>
            </button>
          </>}
          <label>Saved connections</label>
          {savedConnections.length > 0 ? <>
            <div className="saved-connections">
              {savedConnections.map((item) => (
                <div className="saved-connection" key={item.id}>
                  <button className="saved-name" onClick={() => connectSaved(item)} disabled={connecting}>
                    <b>{item.name}</b><span className="muted small">{item.database || 'Default database'}</span>
                  </button>
                  <button title={`Delete ${item.name}`} aria-label={`Delete saved connection ${item.name}`} onClick={() => deleteSaved(item)} disabled={connecting}>Delete</button>
                </div>
              ))}
            </div>
          </> : <div className="muted small empty-connections">No saved connections yet.</div>}
          {connErr && <div className="error">{connErr}</div>}
          <details className="add-connection" open={!status.connected && savedConnections.length === 0}>
            <summary>Add a connection</summary>
            <label>Connection name <span className="muted">(for the vault)</span></label>
            <input value={connectionName} onChange={(e) => setConnectionName(e.target.value)} placeholder="Production, local, analytics…" />
            <label>Connection string</label>
            <input type="password" autoComplete="new-password" value={uri} onChange={(e) => setUri(e.target.value)} onKeyDown={(e) => e.key === 'Enter' && connect()} placeholder="mongodb://localhost:27017" />
            <label>Database <span className="muted">(optional)</span></label>
            <input value={dbName} onChange={(e) => setDbName(e.target.value)} onKeyDown={(e) => e.key === 'Enter' && connect()} placeholder="demo" />
            <div className="connection-actions">
              <button className="primary" onClick={connect} disabled={connecting || !uri}>{connecting ? 'Connecting…' : 'Connect once'}</button>
              <button onClick={saveAndConnect} disabled={connecting || !uri || !connectionName.trim()}>{connecting ? 'Saving…' : 'Save to vault & connect'}</button>
            </div>
          </details>
          <p className="muted small">Saved credentials use Windows Credential Manager or Linux Secret Service. Tip: run <code>sqlmongo --seed</code> to load demo data.</p>
        </div>
      </div>
    )
  }

  return (
    <div className="app">
      <header>
        <b>SQL for MongoDB</b>
        <span className="muted uri">{status.uri}</span>
        <select value={status.database} onChange={(e) => switchDb(e.target.value)} title="Database">
          {[...new Set([status.database!, ...(status.databases || [])])].map((d) => <option key={d}>{d}</option>)}
        </select>
        <button onClick={() => { setShowConnectionSelector(true); setConnErr('') }}>Connections</button>
      </header>
      <div className="body">
        <aside>
          <div className="aside-h">Collections <button className="link" onClick={refreshSchema}>refresh</button></div>
          {schemaLoading && <div className="muted pad">Loading collections…</div>}
          {schemaError && <div className="error schema-error">Could not load collections: {schemaError}</div>}
          {!schemaLoading && !schemaError && colls.length === 0 && <div className="muted pad">No collections in “{status.database}”.</div>}
          {colls.map((c) => (
            <div key={c.name}>
              <div className="coll" onClick={() => toggle(c.name)} onContextMenu={(e) => {
                e.preventDefault()
                setContextMenu({ collection: c.name, x: e.clientX, y: e.clientY })
              }}>
                <span className="caret">{open[c.name] ? '▾' : '▸'}</span>
                <span className="cname" onDoubleClick={() => selectCollection(c.name)} title="Double-click to query">{c.name}</span>
                <span className="muted small">{c.count ?? ''}</span>
              </div>
              {open[c.name] && (fields[c.name] || []).map((f) => (
                <div className="field" key={f.name} title={`${f.name}: ${f.type} (${Math.round(f.coverage * 100)}% of sampled docs)`}>
                  <span>{f.name}</span><span className="muted small">{f.type}</span>
                </div>
              ))}
            </div>
          ))}
        </aside>
        <main>
          <div className="editor">
            <CodeMirror value={text} height="170px" extensions={ext} theme="light"
              basicSetup={{ foldGutter: false }}
              onChange={(v) => { setText(v); localStorage.setItem('sql', v) }} />
            <div className="toolbar">
              <button className="primary" onClick={run} disabled={running}>{running ? 'Running…' : '▶ Run'} <span className="kbd">Ctrl+Enter</span></button>
              {running && <button onClick={() => abort.current?.abort()}>Cancel</button>}
              <button onClick={translate}>Show pipeline</button>
              <button onClick={() => { setDataMode('query'); setTab('results') }}>SQL results</button>
              <select value={maxRows} onChange={(e) => { setMaxRows(+e.target.value); localStorage.setItem('maxRows', e.target.value) }} title="Row limit">
                {[100, 500, 1000, 5000, 10000, 50000].map((n) => <option key={n} value={n}>{n.toLocaleString()} rows max</option>)}
              </select>
              <span className="spacer" />
              {EXAMPLES.map(([n, q]) => <button key={n} className="chip" onClick={() => setText(q)}>{n}</button>)}
            </div>
          </div>
          <div className="tabs">
            {(['results', 'pipeline', 'history'] as const).map((t) => <button key={t} className={tab === t ? 'on' : ''} onClick={() => setTab(t)}>{t}</button>)}
            <span className="spacer" />
            {tab === 'results' && dataMode === 'table' && tableData && selectedTableName && (
              <span className="muted small table-pager">
                {tableData.total.toLocaleString()} documents · Page {tableData.total === 0 ? 0 : tableData.page + 1} of {Math.max(1, Math.ceil(tableData.total / tableData.pageSize)).toLocaleString()}
                <button disabled={tableLoading || tableData.page === 0} onClick={() => browseTable(selectedTableName, tableData.page - 1)}>Previous</button>
                <button disabled={tableLoading || (tableData.page + 1) * tableData.pageSize >= tableData.total} onClick={() => browseTable(selectedTableName, tableData.page + 1)}>Next</button>
                <select value={tablePageSize} onChange={(e) => { const size = +e.target.value; setTablePageSize(size); if (selectedTableName) browseTable(selectedTableName, 0, size) }} title="Documents per page">
                  {[25, 50, 100, 250, 500].map((n) => <option key={n} value={n}>{n} / page</option>)}
                </select>
              </span>
            )}
            {result && tab === 'results' && dataMode === 'query' && !err && (
              <span className="muted small">
                {result.rowCount.toLocaleString()} row{result.rowCount === 1 ? '' : 's'}{result.truncated ? ` (truncated at ${maxRows.toLocaleString()})` : ''} · {result.elapsedMs} ms
                <button className="link" onClick={() => download('result.csv', csvOf(result), 'text/csv')}>CSV</button>
                <button className="link" onClick={() => download('result.json', JSON.stringify(result.rows.map((r) => Object.fromEntries(r.map((v, i) => [result.columns[i], v]))), null, 2), 'application/json')}>JSON</button>
              </span>
            )}
          </div>
          <div className="out">
            {tab === 'results' && err && <div className="error big"><b>{err.stage === 'parse' ? 'Syntax error' : err.stage === 'translate' ? 'Cannot translate' : 'MongoDB error'}</b><pre>{err.message}</pre></div>}
            {tab === 'results' && !err && dataMode === 'table' && tableLoading && <div className="muted pad">Loading table…</div>}
            {tab === 'results' && !err && dataMode === 'table' && !tableLoading && tableData && (tableData.columns.length === 0 || tableData.rows.length === 0
              ? <div className="muted pad">{tableData.total === 0 ? 'This collection is empty.' : 'No documents on this page.'}{tableData.columns.length > 0 && <> Fields: {tableData.columns.join(', ')}</>}</div>
              : <Grid columns={tableData.columns} rows={tableData.rows} onSelect={(v, col) => setCell({ v, col })} />)}
            {tab === 'results' && !err && dataMode === 'query' && result && (result.columns.length === 0 || result.rowCount === 0
              ? <div className="muted pad">{result.columns.length ? <>0 rows. Columns: {result.columns.join(', ')}</> : '0 rows'}</div>
              : <Grid columns={result.columns} rows={result.rows} onSelect={(v, col) => setCell({ v, col })} />)}
            {tab === 'results' && !err && dataMode === 'query' && !result && <div className="muted pad">Run a query to see rows here.</div>}
            {tab === 'pipeline' && (pipeline ? <div className="pipe"><button className="link" onClick={() => navigator.clipboard.writeText(pipeline)}>copy</button><pre>{pipeline}</pre></div> : <div className="muted pad">Run a query or click “Show pipeline”.</div>)}
            {tab === 'history' && (hist.length === 0 ? <div className="muted pad">No history yet.</div> : hist.map((h) => (
              <div className="hist" key={h.at} onClick={() => { setText(h.sql); setTab('results') }}>
                <span className={h.ok ? 'ok' : 'bad'}>{h.ok ? '✓' : '✗'}</span><pre>{h.sql}</pre><span className="muted small">{new Date(h.at).toLocaleTimeString()}</span>
              </div>
            )))}
          </div>
          {cell && tab === 'results' && (
            <div className="inspect"><b>{cell.col}</b>
              <pre>{typeof cell.v === 'object' && cell.v !== null ? JSON.stringify(cell.v, null, 2) : show(cell.v as Cell)}</pre>
            </div>
          )}
        </main>
      </div>
      {contextMenu && (
        <div className="context-backdrop" onClick={() => setContextMenu(null)} onContextMenu={(e) => { e.preventDefault(); setContextMenu(null) }}>
          <div
            className="collection-menu"
            role="menu"
            style={{
              left: Math.max(4, Math.min(contextMenu.x, window.innerWidth - 184)),
              top: Math.max(4, Math.min(contextMenu.y, window.innerHeight - 84)),
            }}
            onClick={(e) => e.stopPropagation()}
          >
            <button role="menuitem" onClick={() => { const name = contextMenu.collection; setContextMenu(null); void browseTable(name) }}>View data</button>
            <button role="menuitem" onClick={() => selectCollection(contextMenu.collection)}>Select query</button>
          </div>
        </div>
      )}
    </div>
  )
}
