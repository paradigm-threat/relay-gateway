#!/usr/bin/env node
/**
 * M1–M6 smoke: SI classify → cache lookup HIT (distro seed); destructive confirm;
 * durable/peer HTTP; seed HIT after empty store (source=distro); backends on miss
 * (extended OS template → builtin → put → HIT source=backend).
 * Usage: node scripts/validate-clevos-os-mcp.mjs [baseUrl]
 *
 * Endpoint: POST /api/mcp/clevos-os  (sibling of per-repo /api/mcp/:repo)
 */
const base = (process.argv[2] || 'http://127.0.0.1:8080').replace(/\/$/, '')
const path = `${base}/api/mcp/clevos-os`

async function rpc (method, params, id = 1) {
  const res = await fetch(path, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id, method, params: params || {} }),
  })
  const body = await res.json()
  return { status: res.status, body }
}

function toolPayload (body) {
  const text = body?.result?.content?.[0]?.text
  if (!text) return null
  try {
    return JSON.parse(text)
  } catch {
    return { raw: text }
  }
}

async function main () {
  let failed = false

  const health = await fetch(`${path}?health=1`)
  const hj = await health.json()
  console.log('health', health.status, hj)
  if (!health.ok || hj.mcpEnabled !== true || hj.seedCount !== 24) {
    console.error('health check failed (need mcpEnabled + seedCount=24)')
    failed = true
  }

  const del = await fetch(path, { method: 'DELETE' })
  console.log('delete', del.status)
  if (del.status !== 204) failed = true

  const init = await rpc('initialize', {
    protocolVersion: '2024-11-05',
    capabilities: {},
    clientInfo: { name: 'validate-clevos-os', version: '0' },
  }, 1)
  console.log('initialize', init.status, init.body?.result?.serverInfo)
  if (init.status !== 200 || init.body?.result?.serverInfo?.name !== 'clevos-os') failed = true

  const list = await rpc('tools/list', {}, 2)
  const tools = (list.body?.result?.tools || []).map((t) => t.name)
  console.log('tools/list', list.status, tools.join(', '))
  for (const need of [
    'si_classify',
    'si_cache_lookup',
    'si_curate_topics',
    'si_outbox_delta',
    'si_jobs_list',
    'si_panel_snapshot',
    'si_job_approve',
    'si_topic_reassign',
    'si_curation_get_rules',
    'si_curation_run_once',
    'os_fs_find',
    'os_sys_shutdown',
    'os_pkg_install',
    'os_git_status',
    'os_git_commit',
  ]) {
    if (!tools.includes(need)) {
      console.error('missing tool', need)
      failed = true
    }
  }

  // Demo 1: shutdown
  const c1 = await rpc('tools/call', { name: 'si_classify', arguments: { ask: 'Shut down' } }, 3)
  const class1 = toolPayload(c1.body)
  console.log('classify shutdown', class1)
  if (class1?.template_id !== 'os.sys.shutdown') failed = true

  const l1 = await rpc('tools/call', {
    name: 'si_cache_lookup',
    arguments: { template_id: class1.template_id, slots: class1.slots || {} },
  }, 4)
  const hit1 = toolPayload(l1.body)
  console.log('lookup shutdown', hit1?.status, hit1?.source, hit1?.plan?.steps?.[0]?.tool)
  if (hit1?.status !== 'HIT' || hit1?.plan?.steps?.[0]?.tool !== 'os_sys_shutdown') failed = true
  // M5: curated distro seed → HIT with source=distro (empty durable store still HITs)
  if (hit1?.source !== 'distro') {
    console.error('expected seed HIT source=distro, got', hit1?.source)
    failed = true
  }

  // Demo 2: install app (slot rebind)
  const c2 = await rpc('tools/call', { name: 'si_classify', arguments: { ask: 'Install Firefox' } }, 5)
  const class2 = toolPayload(c2.body)
  console.log('classify install', class2)
  if (class2?.template_id !== 'os.pkg.install' || class2?.slots?.package !== 'firefox') failed = true

  const l2 = await rpc('tools/call', {
    name: 'si_cache_lookup',
    arguments: { template_id: class2.template_id, slots: class2.slots },
  }, 6)
  const hit2 = toolPayload(l2.body)
  console.log('lookup install', hit2?.status, hit2?.plan?.steps?.[0]?.args)
  if (hit2?.status !== 'HIT' || hit2?.plan?.steps?.[0]?.args?.package !== 'firefox') failed = true
  if (hit2?.plan?.steps?.[0]?.confirm_required !== true) failed = true

  // Destructive gate (M1/M2): no confirm → confirm_required
  const shut = await rpc('tools/call', { name: 'os_sys_shutdown', arguments: {} }, 7)
  const shutBody = toolPayload(shut.body)
  console.log('shutdown no confirm', shutBody?.status, shutBody?.executed)
  if (shutBody?.status !== 'confirm_required' || shutBody?.executed !== false) failed = true

  // M2: confirm: true → executed (simulated; never host power in this smoke)
  const shutOk = await rpc('tools/call', {
    name: 'os_sys_shutdown',
    arguments: { confirm: true, delay_sec: 60 },
  }, 8)
  const shutOkBody = toolPayload(shutOk.body)
  console.log('shutdown confirm', shutOkBody?.scheduled, shutOkBody?.executed, shutOkBody?.mode)
  if (shutOkBody?.scheduled !== true || shutOkBody?.executed !== true || shutOkBody?.mode !== 'simulated') {
    failed = true
  }

  const pkgOk = await rpc('tools/call', {
    name: 'os_pkg_install',
    arguments: { package: 'firefox', confirm: true },
  }, 9)
  const pkgOkBody = toolPayload(pkgOk.body)
  console.log('pkg install confirm', pkgOkBody?.queued, pkgOkBody?.executed, pkgOkBody?.mode)
  if (pkgOkBody?.executed !== true || pkgOkBody?.package !== 'firefox') failed = true

  // HIT plan never silent-executes
  const hitExec = await rpc('tools/call', {
    name: hit1?.plan?.steps?.[0]?.tool || 'os_sys_shutdown',
    arguments: {},
  }, 10)
  const hitExecBody = toolPayload(hitExec.body)
  console.log('HIT step without confirm', hitExecBody?.status, hitExecBody?.executed)
  if (hitExecBody?.status !== 'confirm_required' || hitExecBody?.executed !== false) failed = true

  const stats = await rpc('tools/call', { name: 'si_cache_stats', arguments: {} }, 11)
  const statsBody = toolPayload(stats.body)
  console.log('stats', statsBody)
  if (!statsBody?.persist_path) {
    console.error('stats missing persist_path (M4)')
    failed = true
  }

  // M4 peer HTTP health
  const siHealth = await fetch(`${base}/api/si-cache`)
  const siHj = await siHealth.json()
  console.log('si-cache health', siHealth.status, {
    ok: siHj.ok,
    seedCount: siHj.seedCount,
    seedOrigin: siHj.seedOrigin,
    persistPath: siHj.persistPath,
  })
  if (!siHealth.ok || siHj.ok !== true || siHj.seedCount !== 24) {
    console.error('si-cache health failed')
    failed = true
  }
  if (!siHj.seedOrigin) {
    console.error('si-cache missing seedOrigin (M5)')
    failed = true
  }

  // M4 put → local lookup HIT (custom template)
  const put = await rpc('tools/call', {
    name: 'si_cache_put',
    arguments: {
      template_id: 'os.demo.smoke',
      slots_schema: ['x'],
      summary: 'Smoke {{x}}',
      privacy: 'local',
      plan: { steps: [{ tool: 'os_sys_status', args: {}, confirm_required: false }] },
    },
  }, 12)
  const putBody = toolPayload(put.body)
  console.log('put smoke', putBody?.stored, putBody?.persisted)
  if (putBody?.stored !== true) failed = true

  const lPut = await rpc('tools/call', {
    name: 'si_cache_lookup',
    arguments: { template_id: 'os.demo.smoke', slots: { x: '1' } },
  }, 13)
  const hitPut = toolPayload(lPut.body)
  console.log('lookup put', hitPut?.status, hitPut?.source)
  if (hitPut?.status !== 'HIT' || hitPut?.source !== 'local') failed = true

  // M4 peer PUT → entry GET (LAN plumbing; agents stay on MCP)
  const peerPut = await fetch(`${base}/api/si-cache/entry`, {
    method: 'PUT',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      template_id: 'os.demo.peer',
      slots_schema: ['y'],
      summary: 'Peer {{y}}',
      privacy: 'fleet',
      confirm_required: false,
      plan: { steps: [{ tool: 'os_sys_status', args: {}, confirm_required: false }] },
    }),
  })
  const peerPutJ = await peerPut.json()
  console.log('peer put', peerPut.status, peerPutJ?.stored, peerPutJ?.source)
  if (!peerPut.ok || peerPutJ?.stored !== true || peerPutJ?.source !== 'lan') failed = true

  const peerGet = await fetch(`${base}/api/si-cache/entry?template_id=os.demo.peer`)
  const peerGetJ = await peerGet.json()
  console.log('peer get', peerGet.status, peerGetJ?.template_id, peerGetJ?.source)
  if (!peerGet.ok || peerGetJ?.template_id !== 'os.demo.peer' || peerGetJ?.source !== 'lan') {
    failed = true
  }

  const peerLookup = await fetch(
    `${base}/api/si-cache/lookup?template_id=os.demo.peer&slots=${encodeURIComponent(JSON.stringify({ y: '2' }))}`
  )
  const peerLookupJ = await peerLookup.json()
  console.log('peer lookup', peerLookup.status, peerLookupJ?.status, peerLookupJ?.source)
  if (peerLookupJ?.status !== 'HIT' || peerLookupJ?.source !== 'lan') failed = true

  // Mesh-history prefer (hub may be down — still must return JSON shape)
  const meshHist = await fetch(`${base}/api/si-cache/mesh-history?limit=10`)
  const meshJ = await meshHist.json()
  console.log('mesh-history', meshHist.status, {
    ok: meshJ.ok,
    available: meshJ.available,
    events: Array.isArray(meshJ.events) ? meshJ.events.length : null,
  })
  if (!meshHist.ok || meshJ.ok !== true || !Array.isArray(meshJ.events)) {
    console.error('mesh-history shape failed')
    failed = true
  }
  const meshTool = await rpc('tools/call', {
    name: 'si_mesh_history',
    arguments: { ask: 'SI_CACHE', limit: 8 },
  }, 14)
  const meshToolBody = toolPayload(meshTool.body)
  console.log('si_mesh_history tool', meshToolBody?.ok, meshToolBody?.source)
  if (meshToolBody?.ok !== true || meshToolBody?.source !== 'mesh') {
    console.error('si_mesh_history tool failed')
    failed = true
  }

  // M6: backends on miss — extended OS template not in distro seed
  const cFs = await rpc('tools/call', {
    name: 'si_classify',
    arguments: { ask: 'Delete ~/Downloads/old.zip' },
  }, 15)
  const classFs = toolPayload(cFs.body)
  console.log('classify fs.delete', classFs)
  if (classFs?.template_id !== 'os.fs.delete' || !classFs?.slots?.path) failed = true

  const lFs = await rpc('tools/call', {
    name: 'si_cache_lookup',
    arguments: { template_id: classFs.template_id, slots: classFs.slots },
  }, 16)
  const hitFs = toolPayload(lFs.body)
  console.log('lookup fs.delete backend', hitFs?.status, hitFs?.source, hitFs?.backend, hitFs?.plan?.steps?.[0]?.tool)
  if (
    hitFs?.status !== 'HIT' ||
    hitFs?.source !== 'backend' ||
    hitFs?.backend !== 'builtin' ||
    hitFs?.plan?.steps?.[0]?.tool !== 'os_fs_delete'
  ) {
    console.error('M6 backend-on-miss failed')
    failed = true
  }
  // Second lookup with different slot → local HIT (cached put)
  const lFs2 = await rpc('tools/call', {
    name: 'si_cache_lookup',
    arguments: { template_id: 'os.fs.delete', slots: { path: '/tmp/x' } },
  }, 17)
  const hitFs2 = toolPayload(lFs2.body)
  console.log('lookup fs.delete cached', hitFs2?.status, hitFs2?.source, hitFs2?.plan?.steps?.[0]?.args?.path)
  if (hitFs2?.status !== 'HIT' || hitFs2?.source !== 'local' || hitFs2?.plan?.steps?.[0]?.args?.path !== '/tmp/x') {
    failed = true
  }

  // Phase 16 / C1 — git seed offline HIT (distro)
  const cGit = await rpc('tools/call', {
    name: 'si_classify',
    arguments: { ask: 'Git status' },
  }, 18)
  const classGit = toolPayload(cGit.body)
  console.log('classify git status', classGit)
  if (classGit?.template_id !== 'os.git.status') failed = true

  const lGit = await rpc('tools/call', {
    name: 'si_cache_lookup',
    arguments: { template_id: classGit.template_id, slots: classGit.slots || {} },
  }, 19)
  const hitGit = toolPayload(lGit.body)
  console.log('lookup git status', hitGit?.status, hitGit?.source, hitGit?.plan?.steps?.[0]?.tool)
  if (
    hitGit?.status !== 'HIT' ||
    hitGit?.source !== 'distro' ||
    hitGit?.plan?.steps?.[0]?.tool !== 'os_git_status'
  ) {
    console.error('C1 git status distro HIT failed')
    failed = true
  }

  const cCommit = await rpc('tools/call', {
    name: 'si_classify',
    arguments: { ask: 'Commit these changes' },
  }, 20)
  const classCommit = toolPayload(cCommit.body)
  console.log('classify commit', classCommit)
  if (classCommit?.template_id !== 'os.git.commit') failed = true

  const lCommit = await rpc('tools/call', {
    name: 'si_cache_lookup',
    arguments: { template_id: 'os.git.commit', slots: classCommit.slots || {} },
  }, 21)
  const hitCommit = toolPayload(lCommit.body)
  console.log(
    'lookup commit',
    hitCommit?.status,
    hitCommit?.source,
    hitCommit?.plan?.steps?.map((s) => s.tool)
  )
  if (
    hitCommit?.status !== 'HIT' ||
    hitCommit?.source !== 'distro' ||
    hitCommit?.plan?.steps?.[2]?.tool !== 'os_git_commit' ||
    hitCommit?.plan?.steps?.[2]?.confirm_required !== true
  ) {
    console.error('C1 git commit distro HIT failed')
    failed = true
  }

  const gitNoConfirm = await rpc('tools/call', {
    name: 'os_git_commit',
    arguments: { message: 'smoke' },
  }, 22)
  const gitNoConfirmBody = toolPayload(gitNoConfirm.body)
  console.log('git commit no confirm', gitNoConfirmBody?.status, gitNoConfirmBody?.executed)
  if (gitNoConfirmBody?.status !== 'confirm_required' || gitNoConfirmBody?.executed !== false) {
    failed = true
  }

  // Twofold Cache A: batch curation assigns M1+M2 same topic
  const curate = await rpc('tools/call', {
    name: 'si_curate_topics',
    arguments: {
      use_cache: true,
      lines: [
        { msg_ref: 'smoke-m1', text: 'Install Firefox' },
        { msg_ref: 'smoke-m2', text: 'install chromium too' },
      ],
    },
  }, 30)
  const curBody = toolPayload(curate.body)
  console.log('curate topics', curBody?.status, curBody?.plan?.assignments?.map((a) => a.topic_id))
  const a0 = curBody?.plan?.assignments?.[0]?.topic_id
  const a1 = curBody?.plan?.assignments?.[1]?.topic_id
  if (a0 == null || a0 !== a1) {
    console.error('Cache A batch assignment failed (M1/M2 must share topic)')
    failed = true
  }

  const panel = await rpc('tools/call', { name: 'si_panel_snapshot', arguments: {} }, 31)
  const panelBody = toolPayload(panel.body)
  console.log('panel snapshot topics', panelBody?.topics?.length, 'jobs', panelBody?.jobs?.length)
  if (!Array.isArray(panelBody?.topics)) {
    console.error('si_panel_snapshot missing topics')
    failed = true
  }

  const cFind = await rpc('tools/call', {
    name: 'si_classify',
    arguments: { ask: 'Find files named budget' },
  }, 32)
  const classFind = toolPayload(cFind.body)
  console.log('classify find', classFind)
  if (classFind?.template_id !== 'os.fs.find') failed = true

  const rules = await rpc('tools/call', { name: 'si_curation_get_rules', arguments: {} }, 33)
  const rulesBody = toolPayload(rules.body)
  console.log('curation rules cadence', rulesBody?.rules?.cadence)
  if (rulesBody?.rules?.cadence !== 'daily') {
    console.error('expected default curation cadence daily')
    failed = true
  }

  const statsC5 = await rpc('tools/call', { name: 'si_cache_stats', arguments: {} }, 35)
  const statsC5Body = toolPayload(statsC5.body)
  console.log(
    'cache stats hit_rate',
    statsC5Body?.hit_rate,
    'offline_ready',
    statsC5Body?.offline_ready,
    'distro_hits',
    statsC5Body?.distro_hits
  )
  if (typeof statsC5Body?.hit_rate !== 'number' || statsC5Body?.hit_rate_target !== 0.95) {
    console.error('expected si_cache_stats hit_rate + hit_rate_target')
    failed = true
  }

  const curRun = await rpc('tools/call', {
    name: 'si_curation_run_once',
    arguments: { message: 'smoke daily batch', confirm: true },
  }, 34)
  const curRunBody = toolPayload(curRun.body)
  console.log('curation run_once', curRunBody?.executed, curRunBody?.mode, curRunBody?.committed, curRunBody?.skipped, curRunBody?.error)
  // Host mode when overlay exists; may skip clean or error if overlay missing (caller smoke sets it up).
  if (curRunBody?.confirm_required === true) failed = true
  if (curRunBody?.ok === false && curRunBody?.error === 'curation_repo_missing') {
    console.warn('curation overlay missing — run scripts/ensure-shell-overlay.sh for C3 host commit')
  } else if (curRunBody?.executed !== true && curRunBody?.ok !== true) {
    failed = true
  }

  if (failed) {
    console.error('FAIL')
    process.exitCode = 1
  } else {
    console.log('OK — classify → distro seed HIT + M2 confirm + M4 persist/HTTP + M5 seedOrigin + mesh-history + M6 backends-on-miss + C1 git seed + twofold Cache A + C3 curation')
  }
}

main().catch((e) => {
  console.error(e)
  process.exitCode = 1
})
