import { aggregate } from 'mingo'

const users = [
  { _id: 1, name: 'A', companies: [{ name: 'Google', id: 21 }, { name: 'Facebook', id: 43 }, { name: 'Facebook', id: 9 }] },
  { _id: 2, name: 'B', companies: [] },
  { _id: 3, name: 'C' },
  { _id: 4, name: 'D', companies: null },
  { _id: 5, name: 'E', companies: 'not-an-array' },
  { _id: 6, name: 'F', companies: [{ id: 1 }, { name: 'Facebook', id: 12 }] },
]

const findPipeline = [
  { $project: { _id: 0, c0: '$name', c1: { $let: { vars: { m: { $arrayElemAt: [{ $filter: { input: { $cond: [{ $isArray: '$companies' }, '$companies', []] }, cond: { $eq: ['$$this.name', { $literal: 'Facebook' }] } } }, 0] } }, in: { $ifNull: ['$$m.id', null] } } } } },
]

const findRows = aggregate(users, findPipeline)
if (findRows[0].c1 !== 43) throw new Error(`ARRAY_FIND returned ${findRows[0].c1}, expected 43`)
for (const row of findRows.slice(1, 5)) if (row.c1 !== null) throw new Error('ARRAY_FIND must return NULL for missing/empty/null/non-array values')

const anyPipeline = [
  { $match: { companies: { $elemMatch: { $and: [{ name: 'Facebook' }, { id: { $gt: 10 } }] } } } },
  { $project: { _id: 0, c0: '$$ROOT' } },
]
const anyRows = aggregate(users, anyPipeline)
if (anyRows.length !== 2 || anyRows[0].c0.name !== 'A' || anyRows[1].c0.name !== 'F') throw new Error('ARRAY_ANY did not match indexed elemMatch semantics')

const unnestPipeline = [
  { $replaceRoot: { newRoot: { u: '$$ROOT' } } },
  { $addFields: { 'u.companies': { $cond: [{ $isArray: '$u.companies' }, '$u.companies', []] } } },
  { $unwind: { path: '$u.companies', preserveNullAndEmptyArrays: false } },
  { $addFields: { c: '$u.companies' } },
  { $project: { _id: 0, c0: '$u.name', c1: '$c.name', c2: '$c.id' } },
]
const unnestRows = aggregate(users, unnestPipeline)
if (unnestRows.length !== 5) throw new Error(`UNNEST returned ${unnestRows.length} rows, expected 5 document elements`)

const leftPipeline = [
  { $replaceRoot: { newRoot: { u: '$$ROOT' } } },
  { $addFields: { 'u.companies': { $cond: [{ $isArray: '$u.companies' }, '$u.companies', []] } } },
  { $unwind: { path: '$u.companies', preserveNullAndEmptyArrays: true } },
  { $addFields: { c: '$u.companies' } },
  { $project: { _id: 0, c0: '$u.name', c1: '$c.name' } },
]
const leftRows = aggregate(users, leftPipeline)
if (leftRows.length !== 9) throw new Error(`LEFT UNNEST returned ${leftRows.length} rows, expected 9`)

console.log('Array pipeline semantics passed')
