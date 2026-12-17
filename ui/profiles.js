// Profiles: named sets of settings (a YouTube channel's, a high-quality setup…).
// The picker on the Record page, the list in Settings and the profile window.
// The work itself happens in profiles.rs.
let profiles = { profiles: [], parts: [], active: null, modified: false };
let editProfile = null; // profile window: { id } or { id: null }

const PART_LABELS = {
  quality: 'Video quality',
  sound: 'Sound',
  camera: 'Camera',
  options: 'Recording options',
  source: 'What to record',
  teleprompter: 'Teleprompter look',
  export: 'Export',
  youtube: 'YouTube publishing',
};
const NEW_PROFILE_PARTS = ['quality', 'sound', 'camera', 'options'];
const cap = (s) => String(s || '').charAt(0).toUpperCase() + String(s || '').slice(1);

async function loadProfiles() { applyProfiles(await invoke('profiles_state')); }
function applyProfiles(s) {
  profiles = s;
  paintProfilePicker();
  if ($('#page-settings').classList.contains('active')) renderProfileList();
}
listen('profiles-changed', (e) => applyProfiles(e.payload));
// "Changed since applied" follows every settings change.
const recheckProfiles = debounce(() => loadProfiles().catch(() => {}), 250);
listen('settings-changed', () => { if (profiles.active) recheckProfiles(); });

// ------------------------------------------------------------------ what a part holds, in words
function partSummary(part, v) {
  switch (part) {
    case 'quality': {
      const res = v.resolution === 'native' ? tr('Native resolution') : v.resolution + 'p';
      return I18N.ltr(`${res} · ${v.fps} fps · ${v.codec === 'hevc' ? 'HEVC' : 'H.264'} · ${String(v.format || 'mp4').toUpperCase()}`);
    }
    case 'sound':
      return `${tr(v.mic_id ? 'Microphone on' : 'Microphone off')} · ${tr(v.system_audio ? 'System audio on' : 'System audio off')}`;
    case 'camera':
      return v.camera_enabled ? `${tr('Camera on')} · ${tr(cap(v.camera_shape || 'circle'))}` : tr('Camera off');
    case 'options':
      return `${v.countdown ? tr('{n} s countdown', { n: v.countdown }) : tr('No countdown')} · ${tr(v.show_cursor === false ? 'Cursor hidden' : 'Cursor shown')}`;
    case 'source':
      return tr({ display: 'Full Screen', window: 'Window', area: 'Area' }[v.mode] || 'Full Screen');
    case 'teleprompter': {
      const p = v.prompter || {};
      return tr('Text size {size} · speed {speed}', { size: p.font_size ?? '–', speed: p.speed ?? '–' });
    }
    case 'export':
      return v.export_preset ? `${tr(cap(v.export_preset))} · ${v.export_codec === 'hevc' ? 'HEVC' : 'H.264'}` : tr('As last used');
    case 'youtube': {
      const c = (yt.channels || []).find((x) => x.id === v.youtube_channel);
      const who = tr(cap(v.youtube_privacy || 'private'));
      return `${c ? c.title : tr('Any channel')} · ${who}`;
    }
  }
  return '';
}
const partsText = (p) => p.parts.map((x) => tr(PART_LABELS[x] || x)).join(' · ');

// ------------------------------------------------------------------ picker on the Record page
function paintProfilePicker() {
  const sel = $('#profSelect');
  const list = profiles.profiles;
  const active = list.find((p) => p.id === profiles.active);
  sel.innerHTML =
    (active ? '' : `<option value="" disabled selected>${esc(tr(list.length ? 'Choose a profile…' : 'No profiles yet'))}</option>`) +
    list.map((p) => `<option value="${esc(p.id)}">${esc(p.name)}${p.id === profiles.active && profiles.modified ? ' ' + esc(tr('(changed)')) : ''}</option>`).join('') +
    (active && profiles.modified ? `<option value="__again">${esc(tr('Apply “{name}” again', { name: active.name }))}</option>`: '') +
    `<option value="__manage">${esc(tr(list.length ? 'Manage profiles…' : 'Create a profile…'))}</option>`;
  if (active) sel.value = active.id;
  $('#profHint').textContent = active
    ? (profiles.modified ? tr('Changed since you applied it') : partsText(active))
    : tr('Switch many settings in one click');
}
function manageProfiles() {
  go('settings');
  setTimeout(() => $('#profilesTitle').scrollIntoView({ behavior: 'smooth', block: 'start' }), 80);
}
$('#profSelect').onchange = async (e) => {
  const id = e.target.value;
  if (id === '__manage') {
    paintProfilePicker();
    if (!profiles.profiles.length) openProfileForm(null);
    else manageProfiles();
    return;
  }
  // Picking the profile in use does nothing, so "apply again" has its own entry.
  await applyProfile(id === '__again' ? profiles.active : id);
};
// File › Profiles in the menu bar.
listen('menu-profiles', (e) => (e.payload === 'new' ? openProfileForm(null) : manageProfiles()));
listen('profile-applied', async (e) => {
  const { id } = e.payload;
  await refreshFromSettings();
  const p = profiles.profiles.find((x) => x.id === id);
  if (p) toast(tr('“{name}” applied', { name: p.name }));
});
async function applyProfile(id) {
  const p = profiles.profiles.find((x) => x.id === id);
  try {
    await invoke('profile_apply', { id });
    await refreshFromSettings();
    if (p) toast(tr('“{name}” applied', { name: p.name }));
  } catch (err) {
    showError(tr(String(err)));
    paintProfilePicker();
  }
}

// ------------------------------------------------------------------ list in Settings
function renderProfileList() {
  const list = profiles.profiles;
  const btn = (act, ic, label, text = '') => `<button class="btn sm ${text ? '' : 'ghost'}" data-act="${act}" ${text ? '' : `aria-label="${esc(label)}"`} title="${esc(label)}">${icon(ic)}${esc(text)}</button>`;
  $('#profileRows').innerHTML = list.length ? list.map((p) => {
    const inUse = p.id === profiles.active;
    return `<div class="row profile-row" data-id="${esc(p.id)}">
      <div class="label"><div class="t"><span dir="auto">${esc(p.name)}</span>${inUse ? ` <span class="pf-pill">${esc(tr(profiles.modified ? 'In use, changed' : 'In use'))}</span>` : ''}</div><div class="d">${esc(partsText(p))}</div></div>
      ${btn('apply', 'check', tr('Apply'), tr('Apply'))}
      ${btn('update', 'refresh', tr('Save my current setup into this profile'))}
      ${btn('edit', 'edit', tr('Edit profile'))}
      ${btn('delete', 'trash', tr('Delete profile'))}
    </div>`;
  }).join('') : `<div class="row"><div class="label"><div class="t">${esc(tr('No profiles yet'))}</div><div class="d">${esc(tr('Save your current setup as a profile, like “YouTube channel” or “High quality”, and switch to it in one click.'))}</div></div></div>`;
  $$('#profileRows [data-act]').forEach((b) => (b.onclick = async () => {
    const p = profiles.profiles.find((x) => x.id === b.closest('.profile-row').dataset.id);
    if (!p) return;
    const act = b.dataset.act;
    try {
      if (act === 'apply') await applyProfile(p.id);
      else if (act === 'edit') openProfileForm(p);
      else if (act === 'update') {
        if (!(await courseAsk(tr('Save your current setup into “{name}”? Its {parts} change to what is set now.', { name: p.name, parts: partsText(p) }), tr('Save')))) return;
        await invoke('profile_save', { args: { id: p.id, name: p.name, parts: p.parts, update: true } });
        toast(tr('“{name}” updated', { name: p.name }));
      } else if (act === 'delete') {
        if (!(await courseAsk(tr('Delete the profile “{name}”? Your settings stay as they are.', { name: p.name }), tr('Delete')))) return;
        await invoke('profile_delete', { id: p.id });
      }
    } catch (err) { showError(tr(String(err))); }
  }));
}
$('#profileNew').onclick = () => openProfileForm(null);

// ------------------------------------------------------------------ the profile window
function openProfileForm(p) {
  editProfile = { id: p?.id || null, profile: p || null };
  $('#pfTitle').textContent = tr(p ? 'Edit profile' : 'New profile');
  $('#pfSave').textContent = tr(p ? 'Save' : 'Create profile');
  $('#pfName').value = p?.name || '';
  $('#pfError').textContent = '';
  $('#pfUpdateRow').classList.toggle('hidden', !p);
  $('#pfUpdate').checked = false;
  const chosen = new Set(p ? p.parts : NEW_PROFILE_PARTS);
  $('#pfParts').innerHTML = profiles.parts.map((part) => `
    <label class="pf-part">
      <input type="checkbox" value="${part}" ${chosen.has(part) ? 'checked' : ''} />
      <span class="label"><span class="t">${esc(tr(PART_LABELS[part] || part))}</span><span class="d" data-sum="${part}"></span></span>
    </label>`).join('');
  $$('#pfParts input').forEach((i) => (i.onchange = paintProfileForm));
  // YouTube part: typed in here.
  const v = p && p.parts.includes('youtube') ? p.values : S;
  const ch = $('#pfYtChannel');
  const known = (yt.channels || []).some((c) => c.id === v.youtube_channel);
  // A channel signed out since stays chosen, so saving doesn't quietly drop it.
  const gone = v.youtube_channel && !known && p ? `<option value="${esc(v.youtube_channel)}">${esc(tr('A channel that isn’t signed in now'))}</option>` : '';
  ch.innerHTML = `<option value="">${esc(tr('Any channel'))}</option>` + (yt.channels || []).map((c) => `<option value="${esc(c.id)}">${esc(c.title)}${c.handle ? ` (${esc(c.handle)})` : ''}</option>`).join('') + gone;
  ch.value = known || gone ? v.youtube_channel : '';
  $('#pfYtPrivacy').value = ['private', 'unlisted', 'public'].includes(v.youtube_privacy) ? v.youtube_privacy : 'private';
  $('#pfYtKids').value = v.youtube_kids === true ? 'yes' : v.youtube_kids === false ? 'no' : '';
  $('#pfYtDesc').value = v.youtube_description || '';
  $('#pfUpdate').onchange = paintProfileForm;
  paintProfileForm();
  $('#profileForm').classList.add('show');
  setTimeout(() => $('#pfName').focus(), 50);
}
function paintProfileForm() {
  const p = editProfile?.profile;
  const update = $('#pfUpdate').checked;
  for (const el of $$('#pfParts [data-sum]')) {
    const part = el.dataset.sum;
    // What will be saved: the profile's values for parts it keeps, the current setup otherwise.
    const fromProfile = p && !update && p.parts.includes(part);
    el.textContent = part === 'youtube' ? tr('Set below') : partSummary(part, fromProfile ? p.values : S) + (p && !fromProfile ? ' · ' + tr('current setup') : '');
  }
  const ytPart = $$('#pfParts input').find((i) => i.value === 'youtube');
  $('#pfYoutube').classList.toggle('hidden', !ytPart?.checked);
}
function closeProfileForm() { $('#profileForm').classList.remove('show'); editProfile = null; }
$('#pfCancel').onclick = closeProfileForm;
document.addEventListener('keydown', (e) => { if (e.key === 'Escape' && $('#profileForm').classList.contains('show')) closeProfileForm(); });
$('#pfSave').onclick = async () => {
  const parts = $$('#pfParts input').filter((i) => i.checked).map((i) => i.value);
  const kids = $('#pfYtKids').value;
  const args = {
    id: editProfile.id, name: $('#pfName').value, parts, update: $('#pfUpdate').checked,
    youtube: parts.includes('youtube') ? {
      channel: $('#pfYtChannel').value, privacy: $('#pfYtPrivacy').value,
      made_for_kids: kids === 'yes' ? true : kids === 'no' ? false : null,
      description: $('#pfYtDesc').value,
    } : null,
  };
  $('#pfSave').disabled = true;
  try {
    const isNew = !editProfile.id;
    await invoke('profile_save', { args });
    closeProfileForm();
    toast(tr(isNew ? 'Profile “{name}” created' : 'Profile “{name}” saved', { name: args.name.trim() }));
  } catch (err) {
    $('#pfError').textContent = tr(String(err));
  } finally {
    $('#pfSave').disabled = false;
  }
};
$('#pfName').onkeydown = (e) => { if (e.key === 'Enter') $('#pfSave').click(); };

I18N.onChange(() => { paintProfilePicker(); renderProfileList(); });
loadProfiles().catch((e) => console.warn(e));
