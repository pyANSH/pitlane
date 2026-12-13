(() => {
  'use strict';
  const $ = selector => document.querySelector(selector);
  const $$ = selector => [...document.querySelectorAll(selector)];
  const stage = $('#stage');
  if (!stage) return;
  const panels = ['overview', 'projects', 'databases', 'vault', 'agents', 'deploy', 'devices', 'health'];
  const reduced = matchMedia('(prefers-reduced-motion: reduce)');
  const room = stage.closest('section') || stage.parentElement;
  const themeButton = $('#theme-toggle');
  function paintTheme() {
    const dark = document.documentElement.dataset.theme !== 'light';
    themeButton.setAttribute('aria-label', dark ? 'Switch to light mode' : 'Switch to dark mode');
    themeButton.querySelector('.theme-label').textContent = dark ? 'Light mode' : 'Dark mode';
  }
  themeButton.addEventListener('click', () => {
    const next = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
    document.documentElement.dataset.theme = next;
    try { localStorage.setItem('forge.site.theme', next); } catch (_) {}
    paintTheme();
  });
  paintTheme();
  const projects = [
    {name: 'storefront', stack: 'Next.js', port: '3000', symbol: 'S'},
    {name: 'shop-api', stack: 'Node.js', port: '4000', symbol: 'A'},
    {name: 'worker', stack: 'Background jobs', port: 'queue', symbol: 'W'},
  ];
  const state = {
    panel: 'overview', projects: {storefront: false, 'shop-api': false, worker: false},
    starting: false, infra: false, database: 'PostgreSQL', connected: new Set(), environment: 'dev',
    secrets: {dev: [{name: 'DATABASE_URL', length: 38}, {name: 'PAYMENT_KEY', length: 24}], staging: [{name: 'DATABASE_URL', length: 42}], prod: [{name: 'DATABASE_URL', length: 46}]},
    agentApproved: false, agentReviewed: false, deployTarget: 'Docker over SSH', deployment: 'idle', release: 12,
    device: 'Desk', deviceRunning: {Desk: true, Laptop: false}, diagnosed: false, portFixed: false,
    scenario: 'morning', scenarioDone: {morning: false, broken: false, ship: false}, route: 'server', routeDone: {},
    touring: false, visible: false,
    activeEnv: 'dev', envPhase: 'idle', envFrom: 'dev', envTarget: 'dev', envStep: 0, envConfirm: '', envMessage: '', loggedIn: {dev: true, staging: false, prod: true},
    dbView: 'sizes', guardStep: 0, dbTable: 'orders', query: 'SELECT * FROM orders LIMIT 4', queryResult: '', allowChanges: false,
    copy: 'idle', spaceSelected: new Set(['cache', 'images']), spaceGone: new Set(), spaceTyped: '', spaceFreed: 0,
    branchName: 'feature/checkout-v2', branch: 'idle', releaseEnv: 'dev',
  };
  const envNames = {dev: 'Local', staging: 'Sandbox', prod: 'Production'};
  let tourTimer = 0;
  let scrollStory = null;
  const timers = {stack: [], deploy: [], route: [], env: [], copy: [], branch: []};
  const escape = value => String(value).replace(/[&<>"']/g, char => ({'&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'}[char]));
  const runningCount = () => Object.values(state.projects).filter(Boolean).length;
  const button = (label, action, kind = 'ghost', attrs = '') => `<button type="button" class="button small ${kind}" data-action="${action}" ${attrs}>${label}</button>`;
  const pill = (label, kind = '') => `<span class="pill ${kind}">${label}</span>`;
  const heading = (title, description, action = '') => `<div class="panel-top"><div><h3 class="panel-title">${title}</h3><p class="panel-sub">${description}</p></div>${action}</div>`;
  const row = (symbol, title, description, action = '') => `<div class="row"><span class="row-symbol" aria-hidden="true">${symbol}</span><div class="row-main"><strong>${title}</strong><span class="row-sub">${description}</span></div><div class="row-actions">${action}</div></div>`;

  function clearTimers(group) {
    timers[group].forEach(clearTimeout);
    timers[group] = [];
  }
  // Simulated work (copy, switch) keeps its pace so it can still be cancelled; only decorative pacing collapses.
  const paced = ['env', 'copy', 'branch'];
  function later(group, fn, delay) {
    timers[group].push(setTimeout(fn, reduced.matches && !paced.includes(group) ? 0 : delay));
  }
  function activity(message) {
    const list = $('#activity');
    if (!list) return;
    const li = document.createElement('li');
    const text = document.createElement('span');
    text.textContent = message;
    const time = document.createElement('small');
    time.textContent = 'Just now';
    li.append(text, time);
    list.prepend(li);
    while (list.children.length > 4) list.lastElementChild.remove();
  }
  function reply(message) {
    const node = $('#command-reply');
    if (node) node.textContent = message;
  }
  function controls() {
    const count = runningCount();
    const start = $('#start-stack');
    if (start) {
      start.textContent = state.starting ? 'Stop starting' : count ? 'Stop workspace' : 'Start workspace';
      start.setAttribute('aria-label', count || state.starting ? 'Stop the example workspace' : 'Start the example workspace');
    }
    const status = $('#room-status');
    if (status) status.textContent = state.starting ? 'Bringing the stack online' : count ? `${count} services running` : 'Ready when you are';
    stage.classList.toggle('is-running', count > 0);
    stage.classList.toggle('is-starting', state.starting);
    room.classList.toggle('is-running', count > 0);
    room.classList.toggle('motion-active', state.visible && !reduced.matches && !document.hidden && (count > 0 || state.starting));
    const graphLabel = $('#graph-label');
    if (graphLabel) graphLabel.textContent = state.starting ? 'CONNECTING YOUR STACK' : count ? 'EVERYTHING, CONNECTED' : 'ONE CONNECTED WORKSPACE';
    const stackLabel = $('#stack-label');
    if (stackLabel) stackLabel.textContent = count ? `${count} SERVICES ONLINE` : 'READY TO START';
    $$('[data-node]').forEach(node => {
      node.classList.toggle('is-active', count > 0 && ['projects', 'databases', 'vault'].includes(node.dataset.node));
    });
  }

  const branches = {'feature/checkout-v2': 'checkout_v2', 'fix/order-emails': 'order_emails'};
  function branchBlock() {
    const db = 'shop_api_' + branches[state.branchName];
    const plan = `<table class="data-table compact"><thead><tr><th scope="col">What</th><th scope="col">main</th><th scope="col">${escape(state.branchName)}</th></tr></thead><tbody><tr><td>storefront</td><td class="mono">:3000</td><td class="mono">:3100</td></tr><tr><td>shop-api</td><td class="mono">:4000</td><td class="mono">:4100</td></tr><tr><td>Database</td><td class="mono">shop_api</td><td class="mono">${db}</td></tr></tbody></table>`;
    let body;
    if (state.branch === 'idle') body = row('B', 'Run a branch beside main', 'Its own ports (main’s + 100) and its own database. Main keeps running.', button('Preview a branch…', 'branch-preview', 'orange'));
    else if (state.branch === 'preview') body = `<div class="panel-controls"><label class="panel-sub" for="branch-choice">Branch</label><select id="branch-choice" class="panel-select" data-select="branch">${Object.keys(branches).map(name => `<option${name === state.branchName ? ' selected' : ''}>${name}</option>`).join('')}</select></div><p class="panel-sub">Exactly what the branch gets, before anything is created:</p>${plan}<div class="panel-controls">${button('Create beside main', 'branch-create', 'orange')}${button('Cancel', 'branch-cancel')}</div>`;
    else if (state.branch === 'creating') body = `<div class="terminal">${escape(state.branchName)}\n\nChecking out the branch beside main…\nCreating ${db}…\nRunning its migrations on its own database…</div>`;
    else body = row('B', escape(state.branchName), `storefront localhost:3100 · shop-api localhost:4100 · ${db}`, pill('Running', 'green') + button('Stop branch', 'branch-stop')) + `<p class="panel-sub">Its migrations ran on ${db}. Main’s shop_api was not touched.</p>`;
    return `<div class="panel-block" id="branch-block"><h4 class="block-title">A branch beside main</h4>${body}</div>`;
  }
  function projectPanel() {
    return heading('The whole stack, ready to work.', 'Projects, services and dependencies start in the right order.', button(runningCount() ? 'Stop all' : 'Start all', 'stack', 'orange')) +
      `<div class="panel-controls">${pill('Personal workspace')}${pill('Running on ' + envNames[state.activeEnv])}${pill('Dependencies managed', 'green')}</div>` +
      projects.map(project => row(project.symbol, project.name, `${project.stack} · main · ${project.port === 'queue' ? 'Valkey queue' : 'localhost:' + project.port}`, pill(state.projects[project.name] ? 'Running' : 'Stopped', state.projects[project.name] ? 'green' : '') + button(state.projects[project.name] ? 'Stop' : 'Start', 'project', 'ghost', `data-project="${project.name}"`))).join('') +
      branchBlock() +
      `<div class="panel-note"><strong>More than a process list.</strong> Pitlane finds your projects, starts new ones from a template or a Git link, installs missing dependencies, manages ports and keeps service logs together. Each workspace keeps its own Git identity.</div>`;
  }
  const databaseDetails = {
    PostgreSQL: {env: 'DATABASE_URL', symbol: 'P', description: 'A database and user just for shop-api.', command: 'postgres / shop_api'},
    Valkey: {env: 'REDIS_URL', symbol: 'V', description: 'A shared cache and queue for your background jobs.', command: 'valkey / worker'},
    Mailpit: {env: 'SMTP_URL', symbol: 'M', description: 'Catch development emails before they leave your machine.', command: 'mailpit / storefront'},
  };
  const ladder = [['Warn', 'A note in Pitlane and for your agent'], ['Read-only', 'New writes are refused'], ['Disconnect', 'Whoever keeps writing is cut off'], ['Close it', 'Only this database; others keep running'], ['Stop container', 'The last step. The data stays on disk']];
  const eventSizes = ['3.4', '4.1', '4.2', '4.3', '4.3', '4.3'];
  const tables = {
    orders: {cols: ['id', 'customer', 'total', 'status'], rows: [['1042', 'ana@example.com', '€48.00', 'paid'], ['1043', 'li@example.com', '€12.50', 'paid'], ['1044', 'sam@example.com', '€96.20', 'refunded'], ['1045', 'ana@example.com', '€7.90', 'pending']]},
    customers: {cols: ['id', 'email', 'country', 'orders'], rows: [['311', 'ana@example.com', 'PT', '14'], ['312', 'li@example.com', 'SG', '3'], ['313', 'sam@example.com', 'CA', '6'], ['314', 'noor@example.com', 'AE', '1']]},
    products: {cols: ['sku', 'name', 'price', 'stock'], rows: [['TEA-01', 'Green tea', '€6.00', '120'], ['MUG-02', 'Stone mug', '€14.00', '38'], ['BAG-03', 'Canvas bag', '€19.00', '0'], ['PEN-04', 'Brass pen', '€24.00', '12']]},
  };
  const dockerItems = [
    {id: 'cache', name: 'Build cache', detail: 'Rebuilt whenever it is needed', size: 6.4},
    {id: 'images', name: 'Unused images · 7', detail: 'No project uses them', size: 3.1},
    {id: 'containers', name: 'Stopped containers · 4', detail: 'Left over from old runs', size: 0.1},
    {id: 'volume', name: 'Volume shop_old_pgdata', detail: 'Holds data. Type its name to remove it', size: 2.2, data: true},
  ];
  const dbViews = [['sizes', 'Sizes & guard'], ['browse', 'Browse'], ['copy', 'Copy from Sandbox…'], ['space', 'Free up space'], ['connect', 'Connect']];
  const gb = value => (Math.round(value * 10) / 10).toFixed(1) + ' GB';
  function spaceReady() {
    const picked = dockerItems.filter(item => state.spaceSelected.has(item.id) && !state.spaceGone.has(item.id));
    const needsName = picked.some(item => item.data);
    return {picked, total: picked.reduce((sum, item) => sum + item.size, 0), needsName, ok: picked.length > 0 && (!needsName || state.spaceTyped.trim() === 'shop_old_pgdata')};
  }
  function sizesView() {
    const step = state.guardStep;
    return `<div class="metric-grid"><div class="metric"><span>This drive</span><strong>182<small> GB free</small></strong><span>The real disk, not a guess</span></div><div class="metric"><span>Databases</span><strong>${(1.2 + 0.1 + +eventSizes[step]).toFixed(1)}<small> GB</small></strong><span>Three, measured one by one</span></div><div class="metric"><span>Measured</span><strong>15<small> s</small></strong><span>Every 15 seconds</span></div></div>` +
      row('P', 'shop_api', 'PostgreSQL · 1.2 GB of a 4 GB limit', pill('Within limit', 'green')) +
      row('V', 'worker queue', 'Valkey · 0.1 GB of a 1 GB limit', pill('Within limit', 'green')) +
      row('P', 'events', `PostgreSQL · ${eventSizes[step]} GB of a 4 GB limit`, pill(step ? 'Step ' + step + ' · ' + ladder[step - 1][0] : 'Within limit', step ? 'amber' : 'green')) +
      `<ol class="guard-ladder" aria-label="Storage guard steps for events">${ladder.map(([title, sub], i) => `<li class="${i < step - 1 ? 'done' : i === step - 1 ? 'current' : ''}"${i === step - 1 ? ' aria-current="step"' : ''}><b>${String(i + 1).padStart(2, '0')}</b><strong>${title}</strong><span>${sub}</span></li>`).join('')}</ol>` +
      `<div class="panel-controls">${button(step >= ladder.length ? 'Every step taken' : 'Let events keep growing', 'guard-up', 'orange', step >= ladder.length ? 'disabled' : '')}${button('Undo the last step', 'guard-down', 'ghost', step ? '' : 'disabled')}</div>` +
      `<p class="panel-note"><strong>It never deletes anything.</strong> One step at a time, and each one is undone from the Pitlane window. Lifting a limit works only there too.</p>`;
  }
  function browseView() {
    const table = tables[state.dbTable];
    return `<div class="panel-controls"><label class="panel-sub" for="table-choice">Table</label><select id="table-choice" class="panel-select" data-select="table">${Object.keys(tables).map(name => `<option${name === state.dbTable ? ' selected' : ''}>${name}</option>`).join('')}</select>${pill(state.allowChanges ? 'Changes allowed' : 'Read-only', state.allowChanges ? 'amber' : 'green')}${button(state.allowChanges ? 'Back to read-only' : 'Allow changes', 'db-allow', 'ghost', `aria-pressed="${state.allowChanges}"`)}</div>` +
      `<div class="table-scroll"><table class="data-table compact"><caption class="sr-only">${state.dbTable} in shop_api, first four rows</caption><thead><tr>${table.cols.map(col => `<th scope="col">${col}</th>`).join('')}</tr></thead><tbody>${table.rows.map(cells => `<tr>${cells.map(cell => `<td>${cell}</td>`).join('')}</tr>`).join('')}</tbody></table></div>` +
      `<form class="query-form" data-form="db-query"><label for="db-query" class="sr-only">Query shop_api</label><input id="db-query" class="panel-input" value="${escape(state.query)}" autocomplete="off" spellcheck="false" maxlength="200"><button type="submit" class="button small dark">Run</button></form>` +
      `<p class="panel-feedback">${escape(state.queryResult || 'Try a SELECT, or an UPDATE to see read-only at work.')}</p>` +
      `<p class="panel-note">Tables, rows and a query box, inside Pitlane. An agent can read only its own project’s database.</p>`;
  }
  function copyView() {
    const phase = state.copy;
    const intro = `<p class="panel-sub">Asked every time, never automatic. Only you can start it; agents cannot.</p>`;
    if (phase === 'idle') return intro + `<div class="confirm-box"><strong>Copy Sandbox’s shop_api into Local?</strong><div class="checklist">${['Only reads on the Sandbox side. Nothing there changes.', 'Your old local data stays if the copy fails or you cancel.', 'Afterwards, one button runs the setup steps.'].map(text => `<div class="check-row">${pill('✓', 'green')}<span>${text}</span></div>`).join('')}</div><div class="panel-controls">${button('Copy into Local', 'copy-start', 'orange')}${button('Not now', 'db-view', 'ghost', 'data-view="sizes"')}</div></div>`;
    if (phase === 'reading' || phase === 'restoring') return intro + `<div class="terminal">sandbox / shop_api  →  local / shop_api\n\n${phase === 'reading' ? 'Reading from Sandbox (read-only)…' : '✓ Read 1.1 GB from Sandbox\nRestoring into a fresh local copy…\nYour current local data is still in place.'}</div><div class="panel-controls">${button('Cancel the copy', 'copy-cancel')}</div>`;
    if (phase === 'cancelled') return intro + `<div class="terminal">✓ Copy cancelled\nLocal shop_api is exactly as it was.</div><div class="panel-controls">${button('Start over', 'copy-reset')}</div>`;
    if (phase === 'done') return intro + `<div class="terminal">✓ Read 1.1 GB from Sandbox\n✓ Restored into Local\n✓ Old local copy replaced only now</div><div class="panel-controls">${button('Run the setup steps', 'copy-setup', 'orange')}</div>`;
    if (phase === 'setup') return intro + `<div class="terminal">✓ Copied into Local\nRunning migrate…\nThen seed</div>`;
    return intro + `<div class="terminal">✓ Copied into Local\n✓ migrate · 2 newer migrations applied\n✓ seed · example accounts added\n✓ shop-api restarted against Local</div><div class="panel-controls">${button('Start over', 'copy-reset')}</div>`;
  }
  function spaceView() {
    const ready = spaceReady();
    const items = dockerItems.filter(item => !state.spaceGone.has(item.id));
    return `<p class="panel-sub">What Docker keeps on this computer, with sizes. You tick what goes.</p>` +
      (items.length ? `<div class="space-list">${items.map(item => `<label class="row space-item" for="space-${item.id}"><input type="checkbox" id="space-${item.id}" data-space="${item.id}"${state.spaceSelected.has(item.id) ? ' checked' : ''}><span class="row-main"><strong>${item.name}</strong><span class="row-sub">${item.detail}</span></span>${pill(gb(item.size), item.data ? 'amber' : '')}</label>`).join('')}</div>` : `<p class="empty-note">Nothing left to clear.</p>`) +
      (ready.needsName ? `<div class="confirm-box"><label for="space-confirm">This volume holds data. Type <span class="mono">shop_old_pgdata</span> to remove it.</label><input id="space-confirm" class="panel-input" value="${escape(state.spaceTyped)}" autocomplete="off" spellcheck="false" maxlength="64"></div>` : '') +
      `<div class="panel-controls">${button(ready.picked.length ? 'Free ' + gb(ready.total) : 'Tick something to free', 'space-free', 'orange', ready.ok ? '' : 'disabled')}${state.spaceGone.size ? button('Reset the example', 'space-reset') : ''}</div>` +
      `<p class="panel-feedback">${state.spaceFreed ? `Freed ${gb(state.spaceFreed)}. Projects and their databases were not touched.` : ''}</p>`;
  }
  function connectView() {
    const db = databaseDetails[state.database], attached = state.connected.has(state.database);
    return `<div class="panel-controls"><label class="panel-sub" for="database-choice">Service</label><select id="database-choice" class="panel-select" data-select="database">${Object.keys(databaseDetails).map(name => `<option${name === state.database ? ' selected' : ''}>${name}</option>`).join('')}</select>${button(attached ? 'Disconnect' : 'Connect to project', 'database', attached ? 'ghost' : 'orange')}</div>` +
      row(db.symbol, state.database, db.description, pill(attached ? 'Connected' : 'Available', attached ? 'green' : '')) +
      `<div class="terminal"><span>${attached ? '✓ ' : '+ '}${db.command}</span>\n${attached ? 'Project access created\n' + db.env + ' added to the vault\nReady to start with your app' : 'Choose a service. Connect it once.\nNo connection string pasted into chat.'}</div>` +
      `<div class="panel-note">PostgreSQL, Valkey, MongoDB, MySQL, Mailpit, Kafka, RabbitMQ, NATS, Meilisearch and ClickHouse. Services wake with the projects that use them.</div>`;
  }
  function databasePanel() {
    const views = {sizes: sizesView, browse: browseView, copy: copyView, space: spaceView, connect: connectView};
    return heading('Your data, measured and in reach.', 'Sizes, a storage guard, a browser and a careful copy from the cloud.', pill('Storage guard on', 'green')) +
      `<div class="panel-controls view-switch" role="group" aria-label="Database views">${dbViews.map(([id, label]) => button(label, 'db-view', id === state.dbView ? 'dark' : 'ghost', `data-view="${id}" aria-pressed="${id === state.dbView}"`)).join('')}</div>` +
      views[state.dbView]();
  }
  function switchSteps(from, to) {
    const cloud = env => env !== 'dev', steps = [];
    if (cloud(to)) steps.push(['Check the cloud login', envNames[to] + ' needs a signed-in cloud profile']);
    if (cloud(from)) steps.push(['Close the ' + envNames[from] + ' tunnels', 'Nothing of ' + envNames[from] + ' stays open']);
    else if (cloud(to)) steps.push(['Stop local PostgreSQL and Valkey', envNames[to] + ' brings its own']);
    if (cloud(to)) steps.push(['Open the ' + envNames[to] + ' tunnels', `PostgreSQL → localhost:${to === 'prod' ? 25432 : 15432} · Valkey → localhost:${to === 'prod' ? 26379 : 16379}`]);
    else steps.push(['Start local PostgreSQL and Valkey', 'Ports 5432 and 6379, your data kept'], ['Run the setup steps', 'migrate, then seed']);
    steps.push(['Restart shop-api against ' + envNames[to], 'Its keys come from the vault']);
    return steps;
  }
  function vaultPanel() {
    const busy = state.envPhase === 'running', target = busy || state.envPhase === 'blocked' ? state.envTarget : state.environment;
    const from = busy || state.envPhase === 'blocked' ? state.envFrom : state.activeEnv, same = target === state.activeEnv && !busy;
    const needsName = target === 'prod' && !same && !busy;
    const typed = state.envConfirm.trim() === 'Production';
    const steps = same ? [] : switchSteps(from, target);
    const mark = i => state.envPhase === 'blocked' && i === state.envStep ? pill('!', 'amber') : busy && i < state.envStep ? pill('✓', 'green') : busy && i === state.envStep ? pill('…', 'amber') : pill(String(i + 1));
    return heading('One switch. Everything it needs.', 'An environment brings its databases, tunnels, login and setup steps. Values stay in the vault.', pill('shop-api on ' + envNames[state.activeEnv], 'green')) +
      `<div class="panel-controls" role="group" aria-label="Environment">${['dev', 'staging', 'prod'].map(env => button(envNames[env], 'environment', env === target ? 'dark' : 'ghost', `data-environment="${env}" aria-pressed="${env === target}"${busy ? ' disabled' : ''}`)).join('')}${button(busy ? 'Switching…' : same ? 'Running here' : 'Switch to ' + envNames[target], 'env-switch', 'orange', busy || same || state.envPhase === 'blocked' || (needsName && !typed) ? 'disabled' : '')}</div>` +
      (needsName && state.envPhase === 'idle' ? `<form class="confirm-box" data-form="env-confirm"><label for="env-confirm">Production asks for its name. Type <span class="mono">Production</span> to switch.</label><input id="env-confirm" class="panel-input" value="${escape(state.envConfirm)}" autocomplete="off" spellcheck="false" maxlength="40"><span class="row-sub">Only here, in the Pitlane window. An agent can never type it for you.</span></form>` : '') +
      (state.envPhase === 'blocked' ? `<div class="confirm-box warn"><strong>Your Sandbox cloud login has expired.</strong> <span>Nothing was stopped; shop-api still runs against ${envNames[state.activeEnv]}.</span><div class="panel-controls">${button('Log in to Sandbox', 'env-fix', 'orange')}</div></div>` : '') +
      (same ? `<div class="terminal">✓ shop-api is running against ${envNames[target]}\n${target === 'dev' ? 'Local PostgreSQL :5432 · Valkey :6379' : envNames[target] + ' tunnels open · cloud login valid'}</div>` : `<div class="checklist" aria-label="What Switch does">${steps.map(([title, sub], i) => `<div class="check-row">${mark(i)}<div><strong>${title}</strong><span class="row-sub">${sub}</span></div></div>`).join('')}</div>`) +
      (state.envMessage ? `<p class="panel-feedback">${escape(state.envMessage)}</p>` : '') +
      `<table class="data-table compact"><caption class="panel-sub caption-left">Keys in ${envNames[state.environment]}. Your agent sees names and lengths.</caption><thead><tr><th scope="col">Name</th><th scope="col">Value</th><th scope="col">Agent sees</th></tr></thead><tbody>${state.secrets[state.environment].map(secret => `<tr><td class="mono">${escape(secret.name)}</td><td aria-label="Hidden value">••••••••</td><td>${secret.length} characters</td></tr>`).join('')}</tbody></table>` +
      `<div class="panel-note"><strong>Beyond a secret box.</strong> Inherited settings, import, version history and restore. Production, deleting and lifting a limit work only from the real Pitlane window.</div>` +
      button('Try the secret handoff below', 'vault-jump', 'ghost');
  }
  function agentsPanel() {
    const step = state.agentReviewed ? 3 : state.agentApproved ? 2 : 1;
    return heading('Give your agent a working environment.', 'Tools, sessions and decisions in the same place.', pill(state.agentReviewed ? 'Ready for the next task' : 'Your approval matters', 'green')) +
      `<div class="split"><div class="terminal">agent / shop-api\n\n${state.agentApproved ? '✓ Dependencies installed\n✓ Project started\n✓ Logs available' : 'inspect_project("shop-api")\n→ Dependency missing\nrequest_command_approval()\n→ Waiting for you'}</div><div class="checklist">${[['Understand the workspace', 'Projects, requirements and logs'], ['Approve the next action', 'Keep consequential commands in view'], ['Review the result', 'Inspect the worktree diff']].map(([title, sub], i) => `<div class="check-row"><span class="pill ${i < step ? 'green' : ''}">${i < step ? '✓' : i + 1}</span><div><strong>${title}</strong><span class="row-sub">${sub}</span></div></div>`).join('')}</div></div>` +
      `<div class="panel-controls">${!state.agentApproved ? button('Approve dependency install', 'agent-approve', 'orange') : !state.agentReviewed ? button('Review changes', 'agent-review', 'orange') : button('Start another task', 'agent-reset', 'ghost')}</div>` +
      `<div class="panel-note">MCP tools give agents access to services, databases, logs and code search. Sessions, isolated worktrees and review keep the work organized.</div>`;
  }
  function deployPanel() {
    const busy = ['building', 'checking'].includes(state.deployment);
    const output = state.deployment === 'building' ? 'Building release…\nPreparing application output' : state.deployment === 'checking' ? '✓ Build complete\nChecking the new release…' : state.deployment === 'ready' ? `✓ Release ${state.release} ready\n✓ Health check passed\nPrevious release kept for rollback` : state.deployment === 'rolled-back' ? `✓ Restored release ${state.release}\n✓ Health check passed` : 'Choose a target. Keep the workflow.\nBuild → release → health check';
    return heading('A path beyond localhost.', 'Build and deploy to your own infrastructure.') +
      `<div class="panel-controls"><label class="panel-sub" for="deploy-choice">Target</label><select id="deploy-choice" class="panel-select" data-select="deploy"${busy ? ' disabled' : ''}>${['Docker over SSH', 'Static site', 'Build files'].map(name => `<option${name === state.deployTarget ? ' selected' : ''}>${name}</option>`).join('')}</select>${button(busy ? 'Working…' : 'Deploy release', 'deploy', 'orange', busy ? 'disabled' : '')}${state.deployment === 'ready' ? button('Roll back', 'rollback') : ''}</div>` +
      `<div class="terminal">target / ${escape(state.deployTarget)}\n\n${output}</div>` +
      `<div class="checklist"><div class="check-row">${pill('01')}<span>Build the project</span></div><div class="check-row">${pill('02')}<span>Supply production values from the vault</span></div><div class="check-row">${pill('03')}<span>Check health and keep a way back</span></div></div>`;
  }
  const systems = {Desk: 'Windows', Laptop: 'macOS'};
  function devicesPanel() {
    const on = state.deviceRunning[state.device];
    return heading('Your workspace is bigger than one machine.', 'Switch computers. Keep the same controls.') +
      `<div class="panel-controls">${['Desk', 'Laptop'].map(name => button(name + ' · ' + systems[name], 'device', name === state.device ? 'orange' : 'ghost', `data-device="${name}" aria-pressed="${name === state.device}"`)).join('')}${pill('Paired with Tailscale', 'green')}</div>` +
      row('S', 'storefront', `On ${state.device} (${systems[state.device]}) · forwarded to your local browser`, pill(on ? 'Running' : 'Stopped', on ? 'green' : '') + button(on ? 'Stop remotely' : 'Start remotely', 'remote-project')) +
      `<div class="split"><div class="panel-note"><strong>Another computer, familiar controls.</strong><br>Projects, logs, permissions and remote shells. Service ports arrive in the browser in front of you.</div><div class="panel-note"><strong>And your Android phone.</strong><br>Check your projects, read logs, start or stop services, and acknowledge alerts.</div></div>` +
      `<div class="panel-note"><strong>The same Pitlane on Windows, macOS and Linux.</strong> It updates itself, and rolls back by itself if a new version fails to start. <span class="mono">NODE_ENV=production npm run build</span> works on Windows too, and each service runs on the Node version its project pins.</div>` +
      `<p class="panel-sub">Pair your devices through Tailscale. Access is controlled on the computer you connect to.</p>`;
  }
  function healthPanel() {
    return heading('Less guessing. More knowing.', 'See the resource use, the failure and the next useful action.', pill(state.portFixed ? 'Issue resolved' : 'One thing needs attention', state.portFixed ? 'green' : 'amber')) +
      `<div class="metric-grid"><div class="metric"><span>CPU</span><strong>${runningCount() ? '12' : '2'}<small>%</small></strong><span>Across your projects</span></div><div class="metric"><span>Memory</span><strong>${runningCount() ? '384' : '48'}<small> MB</small></strong><span>Processes and services</span></div><div class="metric"><span>Services</span><strong>${runningCount()}<small> / 3</small></strong><span>In this workspace</span></div></div>` +
      row(state.portFixed ? '✓' : '!', state.portFixed ? 'Port conflict resolved.' : 'Port 3000 is already in use.', state.portFixed ? 'storefront is now using port 3001.' : state.diagnosed ? 'Another process owns the port. Pitlane can choose the next free one.' : 'storefront could not bind its usual address.', button(state.portFixed ? 'Inspect again' : state.diagnosed ? 'Use port 3001' : 'Find the cause', state.portFixed ? 'health-reset' : state.diagnosed ? 'port-fix' : 'diagnose', 'orange')) +
      `<div class="terminal">${state.portFixed ? '[forge] Selected available port :3001\n[storefront] Ready\n[health] Reachable on localhost:3001' : state.diagnosed ? '[diagnose] EADDRINUSE\n[port] Another process is listening on :3000\n[next] Start on the next available port' : '[storefront] Starting…\n[error] listen EADDRINUSE: address already in use :3000\n[forge] Exit details and recent logs saved'}</div>` +
      `<p class="panel-note">Live output, plain-language diagnosis, crash history, portfolio health and resource warnings. The context stays with the project.</p>`;
  }
  const renderers = {projects: projectPanel, databases: databasePanel, vault: vaultPanel, agents: agentsPanel, deploy: deployPanel, devices: devicesPanel, health: healthPanel};
  function renderPanel(preserveFocus = false) {
    const focused = preserveFocus && stage.contains(document.activeElement) ? document.activeElement : null;
    const action = focused?.dataset.action, project = focused?.dataset.project, device = focused?.dataset.device, environment = focused?.dataset.environment, view = focused?.dataset.view, focusId = focused?.id;
    if (state.panel === 'overview') {
      const template = $('#overview-template');
      if (template) stage.replaceChildren(template.content.cloneNode(true));
    } else stage.innerHTML = renderers[state.panel]();
    stage.setAttribute('aria-labelledby', `tab-${state.panel}`);
    $$('[data-panel]').forEach(tab => {
      const on = tab.dataset.panel === state.panel;
      tab.setAttribute('aria-selected', String(on));
      tab.setAttribute('tabindex', on ? '0' : '-1');
      tab.classList.toggle('is-active', on);
    });
    controls();
    if (scrollStory) scrollStory.paint();
    if (!focused) return;
    // Keep keyboard users where they were; fall back to the panel when the control is gone.
    const same = action ? [...stage.querySelectorAll('[data-action]')].find(node => node.dataset.action === action && (!project || node.dataset.project === project) && (!device || node.dataset.device === device) && (!environment || node.dataset.environment === environment) && (!view || node.dataset.view === view)) : focusId ? document.getElementById(focusId) : null;
    if (same && stage.contains(same) && !same.disabled) same.focus({preventScroll: true});
    else if (!stage.contains(document.activeElement)) stage.focus({preventScroll: true});
  }
  function stopTour() {
    clearInterval(tourTimer); tourTimer = 0; state.touring = false;
    const button = $('#tour');
    if (button) {button.textContent = reduced.matches ? 'Next feature' : 'Take a quick tour'; button.setAttribute('aria-pressed', 'false');}
  }
  function selectPanel(name, source = 'user') {
    if (!panels.includes(name)) return;
    if (source === 'user') stopTour();
    state.panel = name;
    renderPanel();
  }
  function updatePanel() {
    // The control-room panels have no raw-secret field; repaint only their own region.
    renderPanel(true);
  }
  function startStack(force) {
    stopTour();
    const start = force === undefined ? !runningCount() && !state.starting : force;
    clearTimers('stack');
    if (!start) {
      state.starting = false; state.infra = false;
      projects.forEach(project => { state.projects[project.name] = false; });
      activity('Workspace stopped. Your settings are kept.');
      updatePanel(); return;
    }
    state.starting = true; state.infra = false;
    activity('Starting the workspace, dependencies first.');
    updatePanel();
    later('stack', () => {state.infra = true; state.connected.add('PostgreSQL'); activity('PostgreSQL is ready. Connection settings supplied.'); controls();}, 380);
    later('stack', () => {state.projects['shop-api'] = true; activity('shop-api is listening on port 4000.'); updatePanel();}, 850);
    later('stack', () => {state.projects.storefront = true; state.projects.worker = true; state.starting = false; activity('storefront and worker are ready. Go build.'); updatePanel();}, 1450);
  }
  function deploy() {
    if (['building', 'checking'].includes(state.deployment)) return;
    clearTimers('deploy'); state.deployment = 'building'; activity('Building the next release.'); updatePanel();
    later('deploy', () => {state.deployment = 'checking'; if (state.panel === 'deploy') updatePanel();}, 650);
    later('deploy', () => {state.deployment = 'ready'; state.release++; activity(`Release ${state.release} is ready. Health checks passed.`); if (state.panel === 'deploy') updatePanel();}, 1350);
  }

  function repaint(panel) { if (state.panel === panel) updatePanel(); }
  function switchEnvironment() {
    const target = state.environment;
    if (state.envPhase === 'running' || target === state.activeEnv) return;
    if (target === 'prod' && state.envConfirm.trim() !== 'Production') return;
    clearTimers('env');
    Object.assign(state, {envPhase: 'running', envFrom: state.activeEnv, envTarget: target, envStep: 0, envMessage: '', envConfirm: ''});
    activity('Switching shop-api to ' + envNames[target] + '.');
    const steps = switchSteps(state.envFrom, target);
    const tick = () => {
      if (state.envStep === 0 && target !== 'dev' && !state.loggedIn[target]) {
        state.envPhase = 'blocked';
        state.envMessage = 'One thing is missing: the ' + envNames[target] + ' cloud login. Nothing was stopped.';
        activity(envNames[target] + ' needs a fresh cloud login. Nothing was stopped.');
        repaint('vault'); return;
      }
      state.envStep++;
      if (state.envStep >= steps.length) {
        state.envPhase = 'idle'; state.activeEnv = target;
        state.envMessage = 'shop-api now runs against ' + envNames[target] + '.';
        activity('shop-api restarted against ' + envNames[target] + '.');
        if (state.panel === 'vault') updatePanel(); else controls();
        return;
      }
      repaint('vault'); later('env', tick, 520);
    };
    updatePanel(); later('env', tick, 520);
  }
  function startCopy() {
    clearTimers('copy'); state.copy = 'reading'; activity('Copying Sandbox’s shop_api into Local. Sandbox is only read.'); updatePanel();
    later('copy', () => {state.copy = 'restoring'; repaint('databases');}, 800);
    later('copy', () => {state.copy = 'done'; activity('Copy finished. Local shop_api replaced.'); repaint('databases');}, 1700);
  }
  function runQuery() {
    const query = state.query.trim(), table = Object.keys(tables).find(name => new RegExp('\\b' + name + '\\b', 'i').test(query));
    if (!query) {state.queryResult = 'Type a query first.'; return;}
    if (/^select\b/i.test(query)) {
      if (table) state.dbTable = table;
      state.queryResult = table ? `4 rows from ${table} · read in 3 ms (example data).` : 'Try one of the tables: orders, customers or products.';
    } else if (state.allowChanges) state.queryResult = 'Changes are allowed here, so Pitlane would run it against your local shop_api. This example changes nothing.';
    else state.queryResult = 'Refused: this browser is read-only. Allow changes first if you really mean it.';
  }

  const scenarioContent = {
    morning: {title: 'Nine o’clock. Zero ritual.', body: 'Yesterday’s app needs an API, a database and a worker. Bring them back together, in the right order, without rebuilding your morning from shell history.', code: '$ cd storefront\n$ start the API\n$ find the database command\n$ where did that worker run?', done: '[forge] PostgreSQL ready\n[forge] shop-api listening :4000\n[forge] worker connected\n[forge] storefront ready :3000', action: 'Start the stack', result: 'The dependencies come up first. Your workspace follows.'},
    broken: {title: '“It stopped” becomes “here’s why.”', body: 'A missing setting, a taken port, an install that never happened. Pitlane keeps the logs and the context, then points you toward the next useful action.', code: '[shop-api] Starting…\n[error] DATABASE_URL is missing\n[process] Exited with code 1', done: '[diagnose] Missing environment value\n[next] Set DATABASE_URL in the vault\n[context] Last output and exit code saved\n[action] Save and restart', action: 'Find the cause', result: 'The failure stays attached to the project. So does the way forward.'},
    switch: {title: 'Same app. Sandbox data.', body: 'Pointing your app at Sandbox used to mean editing files, opening tunnels by hand and finding out the login had expired. Now an environment brings what it needs.', code: '$ edit .env, comment out DATABASE_URL\n$ stop the local database\n$ ssh -L 15432:… sandbox-bastion\n$ cloud login (again)', done: '[forge] Cloud login for Sandbox checked\n[forge] Local PostgreSQL and Valkey stopped\n[forge] Tunnel open: Sandbox PostgreSQL → :15432\n[forge] shop-api restarted against Sandbox', action: 'Switch to Sandbox', result: 'One switch. If something is missing, nothing is stopped.'},
    ship: {title: 'The project works. Now give it a home.', body: 'Keep targets, production settings and release history alongside the project. Build, deploy, check health—and keep a route back if you need it.', code: 'target: your server\ntransport: SSH\nruntime: Docker\nenvironment: production', done: '[build] Release prepared\n[vault] Production values supplied\n[deploy] Health check passed\n[history] Previous release retained', action: 'Build the release', result: 'From a running project to a release you can manage.'},
  };
  function renderScenario() {
    const content = scenarioContent[state.scenario], done = state.scenarioDone[state.scenario];
    if ($('#scenario-title')) $('#scenario-title').textContent = content.title;
    if ($('#scenario-body')) $('#scenario-body').textContent = content.body;
    if ($('#scenario-code')) $('#scenario-code').textContent = done ? content.done : content.code;
    if ($('#scenario-result')) $('#scenario-result').textContent = done ? content.result : 'Try the moment for yourself.';
    if ($('#resolve')) $('#resolve').textContent = done ? 'Play it again' : content.action;
    $$('[data-scenario]').forEach(button => {const on = button.dataset.scenario === state.scenario; button.classList.toggle('is-active', on); button.classList.toggle('selected', on); button.setAttribute('aria-pressed', String(on));});
  }
  function renderVault() {
    const secrets = state.secrets[state.environment];
    if ($('#env-label')) $('#env-label').textContent = envNames[state.environment] + ' vault';
    if ($('#agent-result')) $('#agent-result').textContent = secrets.map(secret => secret.name + ' · ' + secret.length + ' characters').join('\n');
    if ($('#vault-human')) $('#vault-human').textContent = secrets.length + ' values · ••••••••';
    $$('[data-env]').forEach(button => {const on = button.dataset.env === state.environment; button.classList.toggle('is-active', on); button.classList.toggle('selected', on); button.setAttribute('aria-pressed', String(on));});
  }
  const releasePlans = {
    dev: {plan: 'start    PostgreSQL · Valkey on this computer\nsetup    migrate → seed\nrestart  shop-api against Local', note: 'Missing something? Nothing is stopped. One sentence says what, with a button that fixes it.'},
    staging: {plan: 'check    cloud login for Sandbox\nstop     local PostgreSQL · Valkey\nopen     tunnel → Sandbox PostgreSQL :15432\nrestart  shop-api against Sandbox', note: 'Login expired? The switch waits, says so in one sentence, and offers the button that signs you in.'},
    prod: {plan: 'confirm  type “Production”, in the Pitlane window\ncheck    cloud login for Production\nopen     tunnel → Production PostgreSQL :25432\nrestart  shop-api against Production', note: 'Production asks you to type its name. An agent can never do that for you.'},
  };
  function renderRelease() {
    const content = releasePlans[state.releaseEnv];
    if ($('#release-plan')) $('#release-plan').textContent = content.plan;
    if ($('#release-note')) $('#release-note').textContent = content.note;
    $$('[data-release-env]').forEach(button => {const on = button.dataset.releaseEnv === state.releaseEnv; button.classList.toggle('selected', on); button.setAttribute('aria-pressed', String(on));});
  }
  const routes = {
    server: {title: 'Your code. Your infrastructure.', description: 'Deploy containers over SSH, publish a static site, or prepare build files. Keep target settings, health checks and rollback close to the project.', command: 'project: storefront\ntarget: production server\nmethod: Docker over SSH\nsecrets: supplied from the vault', action: 'Follow a release', result: 'Build prepared. Release checked. Previous version retained.'},
    share: {title: '“Can you take a look?” Made simple.', description: 'Share a running app through Tailscale Serve or Funnel. Set an expiry and keep the service, its port and its audience in view.', command: 'project: storefront\nlocal service: :3000\nshare: Tailscale\nexpiry: set by you', action: 'Follow a share', result: 'Service selected. Sharing configured with an expiry.'},
    devices: {title: 'Keep the controls. Change the computer.', description: 'Pair your computers through Tailscale. Switch the workspace, forward app ports to your browser, or check projects and alerts from the Android companion.', command: 'computer: Desk\naccess: approved on Desk\nproject: storefront\ncontrol: Laptop or Android', action: 'Follow the connection', result: 'Computer paired. Access approved. Projects within reach.'},
  };
  function renderRoute() {
    const content = routes[state.route];
    if ($('#route-title')) $('#route-title').textContent = content.title;
    if ($('#route-description')) $('#route-description').textContent = content.description;
    if ($('#route-command')) $('#route-command').textContent = content.command;
    if ($('#route-action')) {$('#route-action').textContent = content.action; $('#route-action').disabled = false;}
    if ($('#route-status')) $('#route-status').textContent = state.routeDone[state.route] ? content.result : 'Choose where the work goes next.';
    $$('[data-route]').forEach(button => {const on = button.dataset.route === state.route; button.classList.toggle('is-active', on); button.classList.toggle('selected', on); button.setAttribute('aria-pressed', String(on));});
  }

  document.addEventListener('click', event => {
    const tab = event.target.closest('[data-panel]');
    if (tab) {selectPanel(tab.dataset.panel); return;}
    const jump = event.target.closest('[data-panel-target]');
    if (jump) {event.preventDefault(); if (jump.dataset.view) state.dbView = jump.dataset.view; selectPanel(jump.dataset.panelTarget); const anchor = jump.dataset.anchor && stage.querySelector('#' + jump.dataset.anchor); if (anchor) stage.scrollTop += anchor.getBoundingClientRect().top - stage.getBoundingClientRect().top - 16; room.scrollIntoView({behavior: reduced.matches ? 'auto' : 'smooth', block: 'start'}); $('#tab-' + state.panel)?.focus({preventScroll: true}); return;}
    const node = event.target.closest('[data-node]');
    if (node) {selectPanel(node.dataset.node); $('#tab-' + state.panel)?.focus({preventScroll: true}); return;}
    const scenario = event.target.closest('[data-scenario]');
    if (scenario) {state.scenario = scenario.dataset.scenario; renderScenario(); return;}
    const environment = event.target.closest('[data-env]');
    if (environment) {if (state.envPhase === 'running') return; state.environment = environment.dataset.env; if (state.envPhase === 'blocked') state.envPhase = 'idle'; state.envMessage = ''; renderVault(); if (state.panel === 'vault') updatePanel(); if ($('#vault-message')) $('#vault-message').textContent = 'Viewing ' + envNames[state.environment] + ' values.'; return;}
    const release = event.target.closest('[data-release-env]');
    if (release) {state.releaseEnv = release.dataset.releaseEnv; renderRelease(); return;}
    const route = event.target.closest('[data-route]');
    if (route) {clearTimers('route'); state.route = route.dataset.route; renderRoute(); return;}
    const actionNode = event.target.closest('[data-action]');
    if (!actionNode || !stage.contains(actionNode)) return;
    stopTour();
    const action = actionNode.dataset.action;
    if (action === 'stack') {startStack(); return;}
    if (action === 'project') {clearTimers('stack'); state.starting = false; const name = actionNode.dataset.project; state.projects[name] = !state.projects[name]; if (state.projects[name]) state.infra = true; activity(name + (state.projects[name] ? ' started.' : ' stopped.'));}
    if (action === 'database') {
      const attached = state.connected.has(state.database);
      attached ? state.connected.delete(state.database) : state.connected.add(state.database);
      if (!attached) {
        const name = databaseDetails[state.database].env;
        if (!state.secrets.dev.some(secret => secret.name === name)) state.secrets.dev.push({name, length: state.database === 'Mailpit' ? 24 : 32});
        renderVault();
      }
      activity(state.database + (attached ? ' disconnected from the project.' : ' connected. Settings added to the vault.'));
    }
    if (action === 'environment') {state.environment = actionNode.dataset.environment; state.envConfirm = ''; state.envMessage = ''; if (state.envPhase === 'blocked') state.envPhase = 'idle'; renderVault();}
    if (action === 'env-switch') {switchEnvironment(); return;}
    if (action === 'env-fix') {state.loggedIn[state.envTarget] = true; state.envPhase = 'idle'; state.envMessage = 'Signed in to ' + envNames[state.envTarget] + '. Press Switch again; nothing else changed.'; activity('Cloud login for ' + envNames[state.envTarget] + ' renewed.');}
    if (action === 'db-view') {state.dbView = actionNode.dataset.view;}
    if (action === 'guard-up') {state.guardStep = Math.min(ladder.length, state.guardStep + 1); activity('Storage guard: events reached step ' + state.guardStep + ', ' + ladder[state.guardStep - 1][0].toLowerCase() + '.');}
    if (action === 'guard-down') {state.guardStep = Math.max(0, state.guardStep - 1); activity('Storage guard step undone from the Pitlane window.');}
    if (action === 'db-allow') {state.allowChanges = !state.allowChanges; state.queryResult = state.allowChanges ? 'Changes allowed for shop_api, in this window only.' : 'Back to read-only.';}
    if (action === 'copy-start') {startCopy(); return;}
    if (action === 'copy-cancel') {clearTimers('copy'); state.copy = 'cancelled'; activity('Copy cancelled. Local data unchanged.');}
    if (action === 'copy-setup') {clearTimers('copy'); state.copy = 'setup'; later('copy', () => {state.copy = 'ready'; activity('Setup steps finished: migrate, seed.'); repaint('databases');}, 900);}
    if (action === 'copy-reset') {clearTimers('copy'); state.copy = 'idle';}
    if (action === 'space-free') {const ready = spaceReady(); if (!ready.ok) return; ready.picked.forEach(item => state.spaceGone.add(item.id)); state.spaceFreed = ready.total; state.spaceTyped = ''; state.spaceSelected.clear(); activity('Freed ' + gb(ready.total) + ' of Docker space.');}
    if (action === 'space-reset') {state.spaceGone.clear(); state.spaceSelected = new Set(['cache', 'images']); state.spaceFreed = 0; state.spaceTyped = '';}
    if (action === 'branch-preview') state.branch = 'preview';
    if (action === 'branch-cancel') state.branch = 'idle';
    if (action === 'branch-create') {clearTimers('branch'); state.branch = 'creating'; activity(state.branchName + ' is being set up beside main.'); later('branch', () => {state.branch = 'running'; activity(state.branchName + ' runs on ports 3100 and 4100.'); repaint('projects');}, 1100);}
    if (action === 'branch-stop') {clearTimers('branch'); state.branch = 'idle'; activity(state.branchName + ' stopped. Its database stays until you remove it in Pitlane.');}
    if (action === 'vault-jump') {$('#vault-form')?.scrollIntoView({behavior: reduced.matches ? 'auto' : 'smooth', block: 'center'}); $('#secret-value')?.focus({preventScroll: true}); return;}
    if (action === 'agent-approve') {state.agentApproved = true; activity('Dependency install approved. Agent can continue.');}
    if (action === 'agent-review') {state.agentReviewed = true; activity('Worktree changes reviewed. Ready for the next task.');}
    if (action === 'agent-reset') {state.agentApproved = false; state.agentReviewed = false;}
    if (action === 'deploy') {deploy(); return;}
    if (action === 'rollback') {state.release = Math.max(1, state.release - 1); state.deployment = 'rolled-back'; activity('Previous release restored. Health check passed.');}
    if (action === 'device') state.device = actionNode.dataset.device;
    if (action === 'remote-project') {state.deviceRunning[state.device] = !state.deviceRunning[state.device]; activity('storefront on ' + state.device + (state.deviceRunning[state.device] ? ' started.' : ' stopped.'));}
    if (action === 'diagnose') {state.diagnosed = true; activity('Diagnosis: port 3000 is occupied.');}
    if (action === 'port-fix') {state.portFixed = true; activity('storefront moved to available port 3001.');}
    if (action === 'health-reset') {state.portFixed = false; state.diagnosed = false;}
    updatePanel();
  });
  document.addEventListener('change', event => {
    if (!event.target.matches('[data-select]')) return;
    stopTour();
    if (event.target.dataset.select === 'database') state.database = event.target.value;
    if (event.target.dataset.select === 'deploy') state.deployTarget = event.target.value;
    if (event.target.dataset.select === 'branch' && branches[event.target.value]) state.branchName = event.target.value;
    if (event.target.dataset.select === 'table' && tables[event.target.value]) {state.dbTable = event.target.value; state.query = 'SELECT * FROM ' + state.dbTable + ' LIMIT 4'; state.queryResult = '';}
    const id = event.target.id; updatePanel(); $('#' + id)?.focus({preventScroll: true});
  });
  document.addEventListener('change', event => {
    const box = event.target.closest('[data-space]');
    if (!box || !stage.contains(box)) return;
    stopTour();
    box.checked ? state.spaceSelected.add(box.dataset.space) : state.spaceSelected.delete(box.dataset.space);
    state.spaceFreed = 0;
    const id = box.id; updatePanel(); $('#' + id)?.focus({preventScroll: true});
  });
  // Typed confirmations update their button in place, so the field keeps focus and caret.
  stage.addEventListener('input', event => {
    if (event.target.id === 'env-confirm') {
      state.envConfirm = event.target.value.slice(0, 40);
      const go = stage.querySelector('[data-action=env-switch]');
      if (go) go.disabled = state.envConfirm.trim() !== 'Production';
    }
    if (event.target.id === 'space-confirm') {
      state.spaceTyped = event.target.value.slice(0, 64);
      const go = stage.querySelector('[data-action=space-free]');
      if (go) go.disabled = !spaceReady().ok;
    }
    if (event.target.id === 'db-query') state.query = event.target.value.slice(0, 200);
  });
  stage.addEventListener('submit', event => {
    const form = event.target.closest('form[data-form]');
    if (!form) return;
    event.preventDefault(); stopTour();
    if (form.dataset.form === 'db-query') {runQuery(); updatePanel(); $('#db-query')?.focus({preventScroll: true});}
    if (form.dataset.form === 'env-confirm') {if (state.envConfirm.trim() === 'Production') switchEnvironment();}
  });
  $$('[data-panel]').forEach(tab => tab.addEventListener('keydown', event => {
    const keys = ['ArrowLeft', 'ArrowRight', 'Home', 'End'];
    if (!keys.includes(event.key)) return;
    event.preventDefault();
    const index = panels.indexOf(tab.dataset.panel);
    const next = event.key === 'Home' ? 0 : event.key === 'End' ? panels.length - 1 : (index + (event.key === 'ArrowRight' ? 1 : -1) + panels.length) % panels.length;
    selectPanel(panels[next]); $('#tab-' + panels[next])?.focus();
  }));
  $('#start-stack')?.addEventListener('click', () => startStack());
  $('#tour')?.addEventListener('click', () => {
    if (state.touring) {stopTour(); return;}
    if (reduced.matches) {selectPanel(panels[(panels.indexOf(state.panel) + 1) % panels.length]); return;}
    if (state.panel === panels[panels.length - 1]) selectPanel('overview', 'tour');
    state.touring = true; $('#tour').textContent = 'Pause tour'; $('#tour').setAttribute('aria-pressed', 'true');
    tourTimer = setInterval(() => {
      const next = panels.indexOf(state.panel) + 1;
      if (next >= panels.length) {stopTour(); return;}
      selectPanel(panels[next], 'tour');
    }, 5000);
  });
  $('#command-form')?.addEventListener('submit', event => {
    event.preventDefault(); stopTour();
    const input = $('#command'); if (!input) return;
    const command = input.value.trim().toLowerCase().slice(0, 200); input.value = '';
    if (!command) {reply('Try “start my workspace”, “connect Postgres”, or “show the logs”.'); return;}
    if (/\bstop\b/.test(command)) {startStack(false); reply('Workspace stopped. Settings kept for next time.');}
    else if (/\bbranch(es)?\b/.test(command)) {selectPanel('projects'); reply('Preview a branch beside main: its own ports and its own database.');}
    else if (/\b(switch|sandbox|production|environments?)\b/.test(command)) {state.environment = /production/.test(command) ? 'prod' : /local/.test(command) ? 'dev' : 'staging'; renderVault(); selectPanel('vault'); reply('Choose an environment and press Switch. Production asks for its name, typed by you.');}
    else if (/\b(disk|space|storage|full|sizes?)\b/.test(command)) {state.dbView = /space|docker/.test(command) ? 'space' : 'sizes'; selectPanel('databases'); reply('Every database and the drive, measured every 15 seconds.');}
    else if (/\b(browse|tables?|query|sql|rows?)\b/.test(command)) {state.dbView = 'browse'; selectPanel('databases'); reply('Tables and rows, read-only unless you allow changes.');}
    else if (/\bcopy\b/.test(command)) {state.dbView = 'copy'; selectPanel('databases'); reply('The copy is yours to start. Pitlane asks every time.');}
    else if (/\b(start|run|resume)\b/.test(command)) {startStack(true); selectPanel('projects'); reply('Starting the workspace, dependencies first.');}
    else if (/\b(postgres|postgresql|database|redis|valkey)\b/.test(command)) {state.database = /redis|valkey/.test(command) ? 'Valkey' : 'PostgreSQL'; state.dbView = 'connect'; selectPanel('databases'); reply('Choose a service and connect it to your project.');}
    else if (/\b(logs?|crash|health|port|diagnose)\b/.test(command)) {selectPanel('health'); reply('Project output and a useful next step, together.');}
    else if (/\b(keys?|secrets?|vault|env)\b/.test(command)) {selectPanel('vault'); reply('Names and lengths for the agent. Values stay in the vault.');}
    else if (/\b(deploy|ship|release)\b/.test(command)) {selectPanel('deploy'); reply('Choose where your next release goes.');}
    else if (/\b(agent|session|worktree)\b/.test(command)) {selectPanel('agents'); reply('Give your agent the workspace context it needs.');}
    else if (/\b(device|computer|phone|remote)\b/.test(command)) {selectPanel('devices'); reply('Your computers, with familiar project controls.');}
    else reply('Explore this workspace with “start”, “switch to Sandbox”, “disk space”, “Postgres”, “logs”, “keys”, “agents”, “deploy” or “devices”.');
  });
  $('#resolve')?.addEventListener('click', () => {
    state.scenarioDone[state.scenario] = !state.scenarioDone[state.scenario];
    if (state.scenario === 'morning' && state.scenarioDone.morning) startStack(true);
    renderScenario();
  });
  $('#vault-form')?.addEventListener('submit', event => {
    event.preventDefault();
    const nameInput = $('#secret-name'), input = $('#secret-value');
    if (!nameInput || !input) return;
    const name = nameInput.value.trim(), length = input.value.length;
    if (!/^[A-Za-z_][A-Za-z0-9_]{0,63}$/.test(name)) {$('#vault-message').textContent = 'Use a name such as PAYMENT_KEY, with letters, numbers and underscores.'; nameInput.focus(); return;}
    if (!length) {$('#vault-message').textContent = 'Try a made-up value to see what the agent receives.'; input.focus(); return;}
    input.value = '';
    const values = state.secrets[state.environment];
    const previous = values.find(value => value.name === name);
    if (previous) previous.length = length; else values.push({name, length});
    renderVault();
    $('#vault-message').textContent = name + ' saved in ' + envNames[state.environment] + '. The agent receives the name and ' + length + '-character length.';
    activity('A value was saved. Its contents stayed out of the agent view.');
    if (state.panel === 'vault') updatePanel();
    input.focus({preventScroll: true});
  });
  $('#route-action')?.addEventListener('click', () => {
    clearTimers('route'); const route = state.route;
    $('#route-action').disabled = true;
    $('#route-status').textContent = 'Connecting the steps…';
    later('route', () => {state.routeDone[route] = true; renderRoute();}, 650);
  });
  scrollStory = (() => {
    const pin = room.querySelector('.room-pin');
    const guide = room.querySelector('.scroll-guide');
    const mode = $('#scroll-mode');
    const instruction = $('#scroll-instruction');
    const fill = $('#scroll-fill');
    let enabled = false, paused = false, frame = 0, measureFrame = 0;
    let top = 0, travel = 1, progress = 0, lastY = window.scrollY;
    function paint() {
      const index = panels.indexOf(state.panel);
      $('#scroll-count').textContent = String(index + 1).padStart(2, '0') + ' / 08';
      fill.style.width = ((index + 1) / panels.length * 100) + '%';
      instruction.textContent = paused ? 'You’re in control' : 'Scroll to explore';
      mode.textContent = paused ? 'Resume scroll' : 'Pause scroll';
      mode.setAttribute('aria-pressed', String(paused));
      $('#scroll-stack').textContent = runningCount() || state.starting ? 'Stop stack' : 'Start stack';
    }
    function pause() { if (enabled) {paused = true; paint();} }
    function update() {
      frame = 0;
      const y = window.scrollY;
      const moved = Math.abs(y - lastY) > 1;
      lastY = y;
      if (!enabled) return;
      progress = Math.max(0, Math.min(1, (y - top) / travel));
      if (paused || state.touring || y < top - 2 || y > top + travel + 2) return;
      const index = Math.min(panels.length - 1, Math.floor(progress * panels.length));
      if (state.panel !== panels[index]) {
        // Pointer or keyboard editing always takes precedence over a scroll scene.
        if (stage.contains(document.activeElement) && document.activeElement.matches('input,select,textarea')) {pause(); return;}
        selectPanel(panels[index], 'scroll');
        stage.scrollTop = 0;
        const tab = $('#tab-' + panels[index]);
        const tabs = tab.parentElement;
        if (tab.offsetLeft < tabs.scrollLeft || tab.offsetLeft + tab.offsetWidth > tabs.scrollLeft + tabs.clientWidth) {
          tabs.scrollLeft = Math.max(0, tab.offsetLeft - tabs.offsetLeft - 20);
        }
      }
      paint();
    }
    function request() { if (!frame) frame = requestAnimationFrame(update); }
    function measure() {
      measureFrame = 0;
      const wasEnabled = enabled;
      enabled = !reduced.matches && innerHeight >= 620;
      room.classList.toggle('scroll-story', enabled);
      guide.hidden = !enabled;
      if (enabled) {
        room.style.setProperty('--story-body', Math.max(310, Math.min(500, innerHeight - 300)) + 'px');
        travel = panels.length * Math.max(220, innerHeight * .38);
        room.style.setProperty('--story-distance', travel + 'px');
        const height = pin.getBoundingClientRect().height;
        room.style.setProperty('--story-height', height + 'px');
        top = room.getBoundingClientRect().top + scrollY - (innerWidth <= 650 ? 10 : 20);
      } else {
        paused = false;
        room.style.removeProperty('--story-height');
        if (wasEnabled) {
          // Removing the long scroll track must not leave the visitor below the page.
          room.scrollIntoView({block: 'start', behavior: 'instant'});
        }
      }
      paint(); request();
    }
    function requestMeasure() { if (!measureFrame) measureFrame = requestAnimationFrame(measure); }
    window.addEventListener('scroll', request, {passive: true});
    window.addEventListener('wheel', () => {if (state.touring) stopTour();}, {passive: true});
    window.addEventListener('touchmove', () => {if (state.touring) stopTour();}, {passive: true});
    window.addEventListener('keydown', event => {
      if (!event.target.matches('input,textarea,select') && ['ArrowUp','ArrowDown','PageUp','PageDown','Home','End',' '].includes(event.key) && state.touring) stopTour();
    });
    window.addEventListener('resize', requestMeasure, {passive: true});
    reduced.addEventListener('change', requestMeasure);
    document.addEventListener('click', event => {
      if (event.target.closest('[data-panel-target]') || room.contains(event.target) && event.target.closest('button,input,select,a') && !event.target.closest('#scroll-mode,.scroll-skip')) pause();
    }, true);
    room.addEventListener('focusin', event => {
      if (event.target.matches('input,select,textarea')) pause();
    });
    room.addEventListener('keydown', event => {
      if (event.target.closest('[role="tablist"]') && ['ArrowLeft','ArrowRight','Home','End'].includes(event.key)) pause();
    }, true);
    mode.addEventListener('click', () => {paused = !paused; if (!paused) stopTour(); paint(); request();});
    $('#scroll-stack').addEventListener('click', () => {pause(); startStack();});
    if ('ResizeObserver' in window) new ResizeObserver(requestMeasure).observe(pin);
    document.fonts?.ready.then(requestMeasure);
    requestMeasure();
    return {paint, get enabled(){return enabled;}, get paused(){return paused;}, get progress(){return progress;}};
  })();
  document.addEventListener('visibilitychange', () => {if (document.hidden) stopTour(); controls();});
  document.addEventListener('keydown', event => {if (event.key === 'Escape') stopTour();});
  reduced.addEventListener('change', () => {stopTour(); controls();});
  if ('IntersectionObserver' in window) {
    new IntersectionObserver(entries => {
      state.visible = entries[0].isIntersecting;
      if (!state.visible) stopTour();
      controls();
    }, {threshold: .08}).observe(room);
    const reveal = new IntersectionObserver(entries => entries.forEach(entry => {
      if (entry.isIntersecting) {entry.target.classList.add('is-visible'); reveal.unobserve(entry.target);}
    }), {threshold: .08});
    $$('.reveal').forEach(element => reveal.observe(element));
  } else {state.visible = true; $$('.reveal').forEach(element => element.classList.add('is-visible'));}
  window.PitlaneStudio = Object.freeze({
    get activePanel() {return state.panel;},
    get running() {return runningCount();},
    get touring() {return state.touring;},
    get environment() {return state.environment;},
    get activeEnvironment() {return state.activeEnv;},
    get databaseView() {return state.dbView;},
    get guardStep() {return state.guardStep;},
    get scrollEnabled() {return scrollStory.enabled;},
    get scrollPaused() {return scrollStory.paused;},
    get scrollProgress() {return scrollStory.progress;},
  });
  renderPanel(); renderScenario(); renderVault(); renderRelease(); renderRoute(); stopTour();
})();
