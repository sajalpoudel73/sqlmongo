import { useMemo, useRef, useState } from 'react'
import type { Cell } from './api'

const ROW_H = 26
const OVERSCAN = 12

export function show(v: Cell): string {
  if (v === null || v === undefined) return 'NULL'
  if (typeof v === 'object') return JSON.stringify(v)
  return String(v)
}

export default function Grid({ columns, rows, onSelect }: { columns: string[]; rows: Cell[][]; onSelect: (c: Cell | undefined, col: string) => void }) {
  const box = useRef<HTMLDivElement>(null)
  const [top, setTop] = useState(0)
  const [sel, setSel] = useState<[number, number] | null>(null)

  const widths = useMemo(
    () =>
      columns.map((c, i) => {
        let m = c.length
        for (let r = 0; r < Math.min(rows.length, 200); r++) m = Math.max(m, show(rows[r][i]).length)
        return Math.min(380, Math.max(70, m * 7.6 + 22))
      }),
    [columns, rows],
  )
  const tpl = `56px ${widths.map((w) => w + 'px').join(' ')}`
  const total = 56 + widths.reduce((a, b) => a + b, 0)
  const h = box.current?.clientHeight ?? 600
  const start = Math.max(0, Math.floor(top / ROW_H) - OVERSCAN)
  const end = Math.min(rows.length, Math.ceil((top + h) / ROW_H) + OVERSCAN)

  return (
    <div className="grid" ref={box} onScroll={(e) => setTop(e.currentTarget.scrollTop)}>
      <div style={{ width: total, minWidth: '100%' }}>
        <div className="grow ghead" style={{ gridTemplateColumns: tpl }}>
          <div className="gcell rn">#</div>
          {columns.map((c, i) => (
            <div className="gcell" key={i} title={c}>{c}</div>
          ))}
        </div>
        <div style={{ height: rows.length * ROW_H, position: 'relative' }}>
          {rows.slice(start, end).map((row, k) => {
            const ri = start + k
            return (
              <div className={'grow' + (ri % 2 ? ' alt' : '')} key={ri} style={{ gridTemplateColumns: tpl, position: 'absolute', top: ri * ROW_H, height: ROW_H }}>
                <div className="gcell rn">{ri + 1}</div>
                {row.map((v, ci) => {
                  const isSel = sel && sel[0] === ri && sel[1] === ci
                  const cls = 'gcell' + (v === null ? ' null' : typeof v === 'number' ? ' num' : typeof v === 'object' ? ' obj' : '') + (isSel ? ' sel' : '')
                  return (
                    <div key={ci} className={cls} title={show(v)} onClick={() => { setSel([ri, ci]); onSelect(v, columns[ci]) }}>
                      {show(v)}
                    </div>
                  )
                })}
              </div>
            )
          })}
        </div>
      </div>
    </div>
  )
}
