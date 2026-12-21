export type Status = { connected: boolean; database?: string; uri?: string; databases?: string[]; defaultUri?: string }
export type SavedConnection = { id: string; name: string; database: string | null }
export type Coll = { name: string; type: string; count: number | null }
export type Field = { name: string; type: string; coverage: number }
export type Cell = string | number | boolean | null | object
export type TablePage = { columns: string[]; rows: Cell[][]; page: number; pageSize: number; total: number }
export type Result = {
  columns: string[]
  rows: Cell[][]
  rowCount: number
  truncated: boolean
  elapsedMs: number
  collection: string | null
  pipeline: string | null
}

export class ApiErr extends Error {
  stage: string
  constructor(msg: string, stage: string) {
    super(msg)
    this.stage = stage
  }
}

const API_BASE_URL = import.meta.env.PROD ? import.meta.env.VITE_API_BASE_URL ?? '' : ''

async function call<T>(
  path: string,
  body?: unknown,
  signal?: AbortSignal,
  method?: 'GET' | 'POST' | 'DELETE',
): Promise<T> {
  const r = await fetch(`${API_BASE_URL}${path}`, {
    method: method || (body === undefined ? 'GET' : 'POST'),
    headers: body === undefined ? undefined : { 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
    signal,
  })
  const text = await r.text()
  let j: any = {}
  try { j = JSON.parse(text) } catch { /* not json */ }
  if (!r.ok) throw new ApiErr(j.error || text || r.statusText, j.stage || 'http')
  return j as T
}

export const api = {
  status: () => call<Status>('/api/status'),
  connect: (uri: string, database?: string) => call<Status>('/api/connect', { uri, database }),
  connections: () => call<{ connections: SavedConnection[] }>('/api/connections'),
  saveConnection: (name: string, uri: string, database?: string) =>
    call<{ connection: SavedConnection }>('/api/connections', { name, uri, database }),
  connectSaved: (id: string) => call<Status>(`/api/connections/${encodeURIComponent(id)}/connect`, {}),
  deleteConnection: (id: string) => call<void>(`/api/connections/${encodeURIComponent(id)}`, undefined, undefined, 'DELETE'),
  useDb: (database: string) => call<Status>('/api/database', { database }),
  schema: () => call<{ database: string; collections: Coll[] }>('/api/schema'),
  fields: (collection: string, refresh = false) =>
    call<{ fields: Field[]; sampled: number }>(`/api/fields?collection=${encodeURIComponent(collection)}&refresh=${refresh}`),
  table: (collection: string, page: number, pageSize: number) =>
    call<TablePage>(`/api/table?collection=${encodeURIComponent(collection)}&page=${page}&pageSize=${pageSize}`),
  query: (sql: string, maxRows: number, signal?: AbortSignal) => call<Result>('/api/query', { sql, maxRows }, signal),
  translate: (sql: string) => call<{ collection: string; pipeline: string }>('/api/translate', { sql }),
}
