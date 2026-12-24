// Course mode. Everything about courses lives here and in courses.rs; the rest
// of the app only asks `courseFinish` whether a finished recording belongs to one.
let courses = { configured: false, built_in: false, accounts: [], expired: [], courses: [] };
let activeCourse = null;   // course being recorded for (course mode is on)
let recordingCourse = null; // course the current recording was started for
let editCourse = null;     // course dialog: { id, folder }
let lesson = null;         // tutorial dialog: { course, path, plan, preset }
let signingIn = false;     // waiting for the browser
const courseProgress = new Map();

const courseById = (id) => courses.courses.find((c) => c.id === id);

async function courseAsk(message, okLabel) {
  return window.__TAURI__.dialog.ask(message, { title: 'Cuecast', kind: 'warning', okLabel, cancelLabel: tr('Cancel') });
}

async function loadCourses() {
  applyCourses(await invoke('courses_state'));
}
function applyCourses(s) {
  courses = s;
  if (activeCourse && !courseById(activeCourse)) setCourseMode(null);
  renderCourses();
  paintCourseBanner();
}
listen('courses-changed', (e) => applyCourses(e.payload));
listen('course-progress', (e) => {
  const { tutorial, progress } = e.payload;
  courseProgress.set(tutorial, progress);
  const row = $(`.lesson[data-id="${tutorial}"]`);
  if (!row) return;
  const pc = Math.round(progress * 100) + '%';
  const bar = $('.ex-progress > div', row);
  if (bar) bar.style.width = pc;
  const t = $('.pct', row);
  if (t) t.textContent = pc;
});
listen('course-uploaded', (e) => toast(tr('“{name}” is in Google Drive', { name: e.payload.name || tr('Tutorial') })));

listen('course-saved', (e) => toast(tr('“{name}” is saved on this Mac', { name: e.payload.name })));

// ------------------------------------------------------------------ Google Drive (optional)
function renderDrive() {
  const { configured, built_in, accounts, expired } = courses;
  const row = (title, text, buttons) => `<div class="row"><div class="label"><div class="t">${title}</div><div class="d">${text}</div></div>${buttons}</div>`;
  const signIn = (label, account = '', cls = '') => `<button class="btn sm ${cls}" data-drive="signin" data-account="${esc(account)}" ${signingIn ? 'disabled' : ''}>${label}</button>`;
  let html;
  if (signingIn) html = row(tr('Continue in your browser'), tr('Sign in with Google there, then come back to Cuecast'), `<button class="btn sm" data-drive="stop">${tr('Cancel')}</button>`);
  else if (!accounts.length) html = row(tr('Google Drive (optional)'), tr('Sign in to upload tutorials to a Drive folder. Without it, they’re saved on this Mac.'), configured ? signIn(tr('Sign in with Google')) : `<button class="btn sm" data-drive="setup">${tr('Sign in with Google')}</button>`);
  else html = accounts.map((a) => (expired.includes(a)
    ? row(esc(a), `<span class="bad">${tr('Your sign-in has expired')}</span>`, signIn(tr('Sign in again'), a, 'primary'))
    : row(esc(a), tr('Signed in to Google Drive. Cuecast can only use the folders you choose and the files it uploads.'), ''))
    .replace(/<\/div>$/, `<button class="btn sm" data-drive="signout" data-account="${esc(a)}">${tr('Sign out')}</button></div>`)).join('');
  const links = [];
  if (!signingIn && accounts.length) links.push(`<button class="link-btn" data-drive="signin" data-account="">${tr('Add another account…')}</button>`);
  if (!signingIn && configured && !built_in) links.push(`<button class="link-btn" data-drive="client">${tr('Change Google client file…')}</button>`);
  if (links.length) html += `<div class="links">${links.join('')}</div>`;
  $('#csDrive').innerHTML = html;
  $$('#csDrive [data-drive]').forEach((b) => (b.onclick = () => driveAction(b.dataset.drive, b.dataset.account || null, b)));
}
async function driveAction(act, account, b) {
  if (act === 'setup') openGoogleSetup();
  else if (act === 'stop') invoke('course_pick_cancel');
  else if (act === 'client') importClient();
  else if (act === 'signin') {
    signingIn = true;
    renderDrive();
    try {
      const a = await invoke('course_sign_in', { account });
      toast(tr('Signed in as {account}', { account: a }));
    } catch (e) { if (String(e) !== 'cancelled') showError(String(e)); }
    signingIn = false;
    renderDrive();
  } else if (act === 'signout') {
    if (!(await courseAsk(tr('Sign out of {account}? Uploads in progress stop, and new tutorials are saved on this Mac only. Videos already in Google Drive stay there.', { account }), tr('Sign out')))) return;
    b.disabled = true;
    try { await invoke('course_disconnect', { account }); toast(tr('Signed out of Google Drive')); } catch (e) { showError(String(e)); }
  }
}

// ------------------------------------------------------------------ page
const LESSON_STATUS = { exporting: 'Exporting…', waiting: 'Waiting to upload…', uploading: 'Uploading…' };
function lessonRow(c, t, i) {
  const busy = t.status in LESSON_STATUS;
  if (!busy || t.status === 'waiting') courseProgress.delete(t.id);
  const pc = Math.round((courseProgress.get(t.id) || 0) * 100) + '%';
  const sub = t.status === 'failed' ? `<span class="bad">${esc(trError(t.error))}</span>`
    : t.status === 'done' ? tr('In Google Drive · {size}', { size: fmtSize(t.size) })
    : t.status === 'saved' ? tr('On this Mac · {size}', { size: fmtSize(t.size) })
    : `${tr(LESSON_STATUS[t.status])}${t.status === 'waiting' ? '' : ` <span class="pct">${pc}</span>`}`;
  const btn = (act, ic, label, text = '') => `<button class="btn sm ghost" data-act="${act}" ${text ? '' : `aria-label="${esc(tr(label))}"`} title="${esc(tr(label))}">${icon(ic)}${esc(tr(text))}</button>`;
  return `<div class="lesson" data-id="${t.id}" data-course="${c.id}">
    <span class="num ${t.status}">${t.status === 'done' ? icon('check') : t.status === 'failed' ? icon('alert') : i + 1}</span>
    <div class="label"><div class="t" dir="auto">${esc(t.name)}</div><div class="d">${sub}</div>
      ${busy && t.status !== 'waiting' ? `<div class="ex-progress"><div style="width:${pc}"></div></div>` : ''}</div>
    ${t.status === 'saved' && c.uploads ? btn('retry', 'export', 'Upload to Google Drive', 'Upload') : ''}
    ${t.status === 'saved' || t.status === 'done' ? btn('reveal', 'folder', 'Show in Finder') : ''}
    ${t.status === 'done' ? btn('open', 'external', 'Open in Google Drive') : ''}
    ${t.status === 'failed' ? btn('retry', 'refresh', 'Try again', 'Retry') : ''}
    ${busy ? btn('cancel', 'close', 'Cancel', 'Cancel') : btn('remove', 'trash', 'Remove from this list')}
  </div>`;
}

function renderCourses() {
  renderDrive();
  $('#csEmpty').classList.toggle('hidden', courses.courses.length > 0);

  const list = $('#csList');
  list.innerHTML = courses.courses.map((c) => `
    <div class="card course" data-id="${c.id}">
      <div class="course-head">
        <span class="course-ic">${icon('course')}</span>
        <div class="label"><h3 dir="auto">${esc(c.name)}</h3>
          <div class="d">${c.folder ? `<button class="link" data-act="folder" title="${esc(tr('Open in Google Drive'))}">${icon('folder')}<span dir="auto">${esc(c.folder.name)}</span></button><span class="acc">${c.uploads ? esc(c.folder.account) : tr('Signed out, saving on this Mac')}</span>` : `${tr('Saved on this Mac')}${courses.accounts.length ? `<button class="link-btn" data-act="edit">${tr('Choose Drive folder…')}</button>` : ''}`}</div></div>
        <button class="btn sm ghost" data-act="edit" aria-label="${esc(tr('Edit course'))}" title="${esc(tr('Edit course'))}">${icon('edit')}</button>
        <button class="btn sm ghost" data-act="delete" aria-label="${esc(tr('Remove course'))}" title="${esc(tr('Remove course'))}">${icon('trash')}</button>
        <button class="btn sm" data-act="library">${icon('film')}${tr('From Library')}</button>
        <button class="btn sm primary" data-act="record">${icon('record')}${tr('Record tutorial')}</button>
      </div>
      ${c.tutorials.length ? `<div class="lessons">${c.tutorials.map((t, i) => lessonRow(c, t, i)).join('')}</div>`
        : `<div class="lessons none">${tr('No tutorials yet. Record one, or add a recording from your Library.')}</div>`}
    </div>`).join('');
  $$('.course-head [data-act]', list).forEach((b) => (b.onclick = () => courseAction(b.dataset.act, b.closest('.course').dataset.id)));
  $$('.lesson [data-act]', list).forEach((b) => (b.onclick = () => {
    const r = b.closest('.lesson').dataset;
    lessonAction(b.dataset.act, r.course, r.id);
  }));
}

async function courseAction(act, id) {
  const c = courseById(id);
  if (!c) return;
  try {
    if (act === 'record') {
      if (state !== 'idle') return toast(tr('Finish the current recording first'), 'err');
      setCourseMode(id);
      go('record');
    } else if (act === 'library') openCoursePicker(id);
    else if (act === 'folder') await invoke('course_open', { course: id, tutorial: null });
    else if (act === 'edit') openCourseForm(c);
    else if (act === 'delete' && (await courseAsk(tr('Remove “{name}” from Cuecast? Its videos aren’t deleted.', { name: c.name }), tr('Remove')))) await invoke('course_delete', { id });
  } catch (e) { showError(String(e)); }
}

async function lessonAction(act, course, tutorial) {
  const t = courseById(course)?.tutorials.find((x) => x.id === tutorial);
  if (!t) return;
  try {
    if (act === 'open') await invoke('course_open', { course, tutorial });
    else if (act === 'reveal') await invoke('course_reveal', { course, tutorial });
    else if (act === 'retry') await invoke('course_retry', { course, tutorial });
    else if (act === 'cancel') await invoke('course_cancel', { tutorial });
    else if (act === 'remove' && (await courseAsk(tr('Remove “{name}” from this list? The video itself isn’t deleted.', { name: t.name }), tr('Remove')))) await invoke('course_remove_tutorial', { course, tutorial });
  } catch (e) { showError(String(e)); }
}

// ------------------------------------------------------------------ course mode on the Record page
function setCourseMode(id) {
  activeCourse = id;
  paintCourseBanner();
}
function paintCourseBanner() {
  const c = activeCourse && courseById(activeCourse);
  $('#courseBanner').classList.toggle('hidden', !c);
  if (!c) return;
  $('#courseBannerName').textContent = c.name;
  $('#courseBannerWhere').textContent = tr(c.uploads ? 'Then it uploads to the course folder.' : 'Then it’s saved on this Mac.');
}
$('#courseExit').onclick = () => setCourseMode(null);

listen('recording-state', (e) => {
  if (e.payload?.state === 'countdown') recordingCourse = activeCourse;
});

/// True when the finished recording belongs to a course (and is handled here).
function courseFinish(path) {
  const c = recordingCourse;
  recordingCourse = null;
  if (!c || !courseById(c)) return false;
  openLesson(c, path);
  return true;
}

// ------------------------------------------------------------------ new / edit course
const hideCourseOverlays = () => {
  // Only this form's own folder choice, never a sign-in started elsewhere.
  if ($('#courseForm').classList.contains('show') && editCourse?.picking) invoke('course_pick_cancel');
  ['#courseForm', '#coursePicker', '#lessonOverlay', '#googleSetup'].forEach((o) => $(o).classList.remove('show'));
};
function openCourseForm(c) {
  editCourse = { id: c?.id || null, folder: c?.folder || null, picking: false };
  $('#cfTitle').textContent = tr(c ? 'Edit course' : 'New course');
  $('#cfSave').textContent = tr(c ? 'Save' : 'Create course');
  $('#cfName').value = c?.name || '';
  $('#cfError').textContent = '';
  paintCourseFolder();
  $('#courseForm').classList.add('show');
  setTimeout(() => $('#cfName').focus(), 50);
}
function paintCourseFolder() {
  const { folder, picking } = editCourse;
  const canPick = courses.configured;
  $('#cfFolder').textContent = picking ? tr('Choose a folder in your browser…') : folder ? folder.name : tr('No folder');
  $('#cfAccount').textContent = picking ? tr('Sign in if asked, select the folder, then press Select') : folder ? folder.account : tr(canPick ? 'Tutorials are saved on this Mac. Choose a folder to upload them too.' : 'Tutorials are saved on this Mac. To upload them too, sign in with Google on the Courses page.');
  $('#cfPick').textContent = tr(picking ? 'Stop' : folder ? 'Change…' : 'Choose folder…');
  $('#cfPick').classList.toggle('hidden', !canPick);
  $('#cfClear').classList.toggle('hidden', picking || !folder);
  $('#cfSave').disabled = picking;
}
$('#csNew').onclick = $('#csNew2').onclick = () => openCourseForm(null);
$('#cfCancel').onclick = hideCourseOverlays;
$('#cfClear').onclick = () => { editCourse.folder = null; paintCourseFolder(); };
$('#cfPick').onclick = async () => {
  const form = editCourse;
  if (form.picking) { invoke('course_pick_cancel'); return; }
  form.picking = true;
  $('#cfError').textContent = '';
  paintCourseFolder();
  try {
    form.folder = await invoke('course_pick_folder', { account: form.folder?.account || courses.accounts[0] || null });
    if (form === editCourse && !$('#cfName').value.trim()) $('#cfName').value = form.folder.name;
  } catch (e) {
    if (form === editCourse && String(e) !== 'cancelled') $('#cfError').textContent = trError(e);
  }
  form.picking = false;
  if (form === editCourse) paintCourseFolder();
};
$('#cfSave').onclick = async () => {
  const name = $('#cfName').value.trim();
  if (!name) { $('#cfError').textContent = tr('Enter a course name.'); $('#cfName').focus(); return; }
  try {
    const before = courseById(editCourse.id)?.folder?.id;
    const id = await invoke('course_save', { id: editCourse.id, name, folder: editCourse.folder });
    const added = editCourse.folder && editCourse.folder.id !== before;
    hideCourseOverlays();
    if (added) await offerUpload(id);
  } catch (e) { $('#cfError').textContent = trError(e); }
};
/// A course just got a Drive folder: its earlier tutorials can go there too.
async function offerUpload(id) {
  await loadCourses();
  const c = courseById(id);
  const saved = c?.uploads ? c.tutorials.filter((t) => t.status === 'saved') : [];
  if (!saved.length) return;
  const question = saved.length === 1 ? 'Upload the tutorial already in “{name}” to Google Drive too?' : 'Upload the {n} tutorials already in “{name}” to Google Drive too?';
  if (!(await courseAsk(tr(question, { n: saved.length, name: c.name }), tr('Upload')))) return;
  for (const t of saved) await invoke('course_retry', { course: id, tutorial: t.id }).catch((e) => showError(String(e)));
}
$('#cfName').onkeydown = (e) => { if (e.key === 'Enter' && !e.isComposing && !$('#cfSave').disabled) $('#cfSave').click(); };

// ------------------------------------------------------------------ add a recording from the Library
async function openCoursePicker(id) {
  const files = await invoke('list_recordings');
  $('#cpEmpty').classList.toggle('hidden', files.length > 0);
  $('#cpList').innerHTML = files.map((f, i) => `<button class="pick" data-i="${i}">${icon('film')}<span class="t" dir="auto">${esc(f.name)}</span><span class="d">${fmtDate(f.modified)} · ${fmtSize(f.size)}</span></button>`).join('');
  $$('#cpList .pick').forEach((b) => (b.onclick = () => { hideCourseOverlays(); openLesson(id, files[b.dataset.i].path); }));
  $('#coursePicker').classList.add('show');
}
$('#cpCancel').onclick = hideCourseOverlays;

// ------------------------------------------------------------------ tutorial name, then export and upload
async function openLesson(course, path) {
  const c = courseById(course);
  let plan;
  try { plan = await invoke('export_plan', { path }); } catch (e) { showError(String(e)); return; }
  lesson = { course, path, plan, preset: plan.presets.some((p) => p.key === S.course_preset) ? S.course_preset : 'high' };
  $('#lsCourse').textContent = c.name;
  $('#lsNote').textContent = c.uploads ? tr('Uploads to the “{folder}” folder in Google Drive. A copy stays on this Mac.', { folder: c.folder.name }) : tr('Saves the video on this Mac.');
  $('#lsGoText').textContent = tr(c.uploads ? 'Export and upload' : 'Export');
  $('#lsSub').textContent = I18N.ltr(`${fmtTime(plan.duration)} · ${Math.round(plan.width)}×${Math.round(plan.height)}`);
  $('#lsThumb').style.backgroundImage = plan.thumbnail ? `url(${plan.thumbnail})` : '';
  $('#lsName').value = '';
  $('#lsError').textContent = '';
  $('#lsGo').disabled = false;
  $('#lsQuality').innerHTML = plan.presets.map((p) => `<option value="${p.key}">${esc(tr(p.label))} — ${I18N.ltr(`${Math.round(p.width)}×${Math.round(p.height)}`)}${I18N.lang === 'ar' ? '، ' : ', '}${p.key === 'original' ? fmtSize(p.bytes_h264) : tr('up to {size}', { size: fmtSize(p.bytes_h264) })}</option>`).join('');
  $('#lsQuality').value = lesson.preset;
  $('#lessonOverlay').classList.add('show');
  setTimeout(() => $('#lsName').focus(), 50);
}
$('#lsCancel').onclick = () => { hideCourseOverlays(); toast(tr('The recording is in your Library. Add it to the course any time.')); };
$('#lsGo').onclick = async () => {
  const name = $('#lsName').value.trim();
  if (!name) { $('#lsError').textContent = tr('Enter a tutorial name.'); $('#lsName').focus(); return; }
  const preset = $('#lsQuality').value;
  $('#lsGo').disabled = true;
  try {
    await invoke('course_add_tutorial', { args: { course: lesson.course, name, path: lesson.path, preset, hevc: false } });
    save({ course_preset: preset });
    hideCourseOverlays();
    go('courses');
  } catch (e) { $('#lsError').textContent = trError(e); }
  $('#lsGo').disabled = false;
};
$('#lsName').onkeydown = (e) => { if (e.key === 'Enter' && !e.isComposing && !$('#lsGo').disabled) $('#lsGo').click(); };
document.addEventListener('keydown', (e) => { if (e.key === 'Escape') hideCourseOverlays(); });

// ------------------------------------------------------------------ Google setup
const openGoogleSetup = () => $('#googleSetup').classList.add('show');
$$('#googleSetup [data-setup]').forEach((b) => (b.onclick = () => invoke('course_open_setup', { page: b.dataset.setup }).catch((e) => showError(String(e)))));
$('#csImport').onclick = () => importClient();
$('#csSetupClose').onclick = () => $('#googleSetup').classList.remove('show');
async function importClient() {
  const path = await window.__TAURI__.dialog.open({ title: tr('Choose the Google client file'), multiple: false, filters: [{ name: 'JSON', extensions: ['json'] }] });
  if (!path) return;
  try {
    await invoke('course_import_client', { path });
    $('#googleSetup').classList.remove('show');
    toast(tr('Google is set up. You can sign in now.'));
  } catch (e) { showError(String(e)); }
}

I18N.onChange(() => {
  renderCourses();
  paintCourseBanner();
});

loadCourses().catch((e) => console.warn(e));
