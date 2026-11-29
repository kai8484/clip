const I = {
  video:
    '<path d="M4 6H2v14c0 1.1.9 2 2 2h14v-2H4V6zm16-4H8c-1.1 0-2 .9-2 2v12c0 1.1.9 2 2 2h12c1.1 0 2-.9 2-2V4c0-1.1-.9-2-2-2zm-8 12.5v-9l6 4.5-6 4.5z" />',
  settings:
    '<path d="M19.14 12.94c.04-.3.06-.61.06-.94 0-.32-.02-.64-.07-.94l2.03-1.58c.18-.14.23-.41.12-.61l-1.92-3.32c-.12-.22-.37-.29-.59-.22l-2.39.96c-.5-.38-1.03-.7-1.62-.94l-.36-2.54c-.04-.24-.24-.41-.48-.41h-3.84c-.24 0-.43.17-.47.41l-.36 2.54c-.59.24-1.13.57-1.62.94l-2.39-.96c-.22-.08-.47 0-.59.22L2.74 8.87c-.12.21-.08.47.12.61l2.03 1.58c-.05.3-.09.63-.09.94s.02.64.07.94l-2.03 1.58c-.18.14-.23.41-.12.61l1.92 3.32c.12.22.37.29.59.22l2.39-.96c.5.38 1.03.7 1.62.94l.36 2.54c.05.24.24.41.48.41h3.84c.24 0 .44-.17.47-.41l.36-2.54c.59-.24 1.13-.56 1.62-.94l2.39.96c.22.08.47 0 .59-.22l1.92-3.32c.12-.22.07-.47-.12-.61l-2.01-1.58zM12 15.6c-1.98 0-3.6-1.62-3.6-3.6s1.62-3.6 3.6-3.6 3.6 1.62 3.6 3.6-1.62 3.6-3.6 3.6z" />',
  cloud:
    '<path d="M16.5088 16.8447c.1475-.5068.0908-.9707-.1553-1.3154-.2246-.3164-.6045-.499-1.0615-.5205l-8.6592-.1123a.1559.1559 0 0 1-.1333-.0713c-.0283-.042-.0351-.0986-.0215-.1553.0283-.084.1123-.1475.2031-.1543l8.7363-.1123c1.0361-.0498 2.1602-.8877 2.5537-1.9136l.499-1.3008c.0215-.0566.0283-.1123.0146-.1689-.5625-2.5469-2.835-4.4453-5.5498-4.4453-2.5039 0-4.6289 1.6182-5.3887 3.8613-.4922-.3652-1.1172-.5625-1.793-.499-1.2021.1191-2.166 1.083-2.2852 2.2852-.0352.3096-.0137.6123.0566.8936C1.6309 13.7197 0 15.3291 0 17.3262c0 .1826.0146.3652.0352.541.0283.0918.1055.1553.2041.1553h15.9668c.0986 0 .1904-.0635.2178-.1621l.0849-.0157zM19.3574 13.0957l-.1904.0068c-.0703 0-.1338.042-.1621.1055l-.3447 1.1875c-.1475.5059-.0908.9697.1553 1.3145.2246.3164.6045.499 1.0615.5205l1.8428.1123c.0566 0 .1055.0283.1338.0703.0283.042.0352.0986.0215.1553-.0283.084-.1123.1475-.2041.1543l-1.9131.1123c-1.04.0498-2.1641.8877-2.5566 1.9136l-.1338.3516c-.0283.0703.0215.1406.0986.1406h6.5977c.084 0 .1553-.0566.1758-.1338.1123-.415.1758-.8516.1758-1.3008 0-2.6162-2.1377-4.707-4.7586-4.707z" />',
  minus: '<svg viewBox="0 0 12 12" fill="none" aria-hidden="true"><path d="M2.5 6H9.5" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" /></svg>',
  x: '<svg viewBox="0 0 12 12" fill="none" aria-hidden="true"><path d="M3 3L9 9M9 3L3 9" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" /></svg>',
  playCard:
    '<svg class="clips-empty-icon" viewBox="0 0 24 24" fill="none" aria-hidden="true"><rect x="2.5" y="4.5" width="19" height="15" rx="2" stroke="currentColor" stroke-width="1.5" /><path d="M10 9L15.5 12L10 15V9Z" fill="currentColor" /></svg>',
  check: '<svg viewBox="0 0 16 16" fill="none" aria-hidden="true"><path d="M3 8.2L6.4 11.5L13 4.8" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" /></svg>',
  share: '<svg viewBox="0 0 16 16" fill="none" aria-hidden="true"><path d="M10.5 3.5H13V6M12.5 3.5L7.5 8.5M6.5 4.5H3.5C2.95 4.5 2.5 4.95 2.5 5.5V12.5C2.5 13.05 2.95 13.5 3.5 13.5H10.5C11.05 13.5 11.5 13.05 11.5 12.5V9.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" /></svg>',
  link: '<svg viewBox="0 0 16 16" fill="none" aria-hidden="true"><path d="M6.6 9.4a2.4 2.4 0 0 0 3.4 0l2-2a2.4 2.4 0 0 0-3.4-3.4l-1 1" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" /><path d="M9.4 6.6a2.4 2.4 0 0 0-3.4 0l-2 2a2.4 2.4 0 0 0 3.4 3.4l1-1" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" /></svg>',
  file: '<svg viewBox="0 0 16 16" fill="none" aria-hidden="true"><path d="M5.5 5.5H13.5V13.5H5.5V5.5Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" /><path d="M10.5 5.5V2.5H2.5V10.5H5.5" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" /></svg>',
  reveal:
    '<svg viewBox="0 0 16 16" fill="none" aria-hidden="true"><path d="M1.5 3.5H6L7.5 5.2H14.5V12.5H1.5V3.5Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" /></svg>',
  rename:
    '<svg viewBox="0 0 16 16" fill="none" aria-hidden="true"><path d="M11.4 2.4L13.6 4.6L5.2 13H3V10.8L11.4 2.4Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" /></svg>',
  trash:
    '<svg viewBox="0 0 16 16" fill="none" aria-hidden="true"><path d="M3 4.5H13M6 4.5V3H10V4.5M5 4.5V13H11V4.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" /></svg>',
}

const TAB_ICONS = (value: string, label: string, icon: string) => `
  <ui-tabs-tab value="${value}">
    <button type="button" class="tab-icon-btn" aria-label="${label}" title="${label}">
      <svg class="tab-icon" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">${icon}</svg>
    </button>
  </ui-tabs-tab>`

const SEGMENTED = (
  id: string,
  ariaLabel: string,
  options: { value: string; label: string }[],
  defaultValue: string,
) => `
  <ui-segmented-control id="${id}" aria-label="${ariaLabel}" default-value="${defaultValue}">
    <ui-segmented-control-indicator></ui-segmented-control-indicator>
    ${options
      .map((o) => `<ui-segmented-control-item value="${o.value}">${o.label}</ui-segmented-control-item>`)
      .join('\n    ')}
  </ui-segmented-control>`

const SLIDER = (
  id: string,
  label: string,
  attrs: string,
  valueId: string,
) => `
  <ui-slider id="${id}" aria-label="${label}" ${attrs}>
    <ui-slider-control class="range-control">
      <ui-slider-track class="range-track">
        <ui-slider-indicator class="range-indicator"></ui-slider-indicator>
        <ui-slider-thumb class="range-thumb" aria-label="${label}"></ui-slider-thumb>
      </ui-slider-track>
    </ui-slider-control>
    <ui-slider-value id="${valueId}" class="slider-value"></ui-slider-value>
  </ui-slider>`

const SWITCH = (id: string, label: string, extra = '') => `
  <ui-switch id="${id}" aria-label="${label}" ${extra}>
    <ui-switch-thumb></ui-switch-thumb>
  </ui-switch>`

const CHECKBOX = (id: string, label: string, extra = '') => `
  <ui-checkbox id="${id}" aria-label="${label}" ${extra}>
    <ui-checkbox-indicator>${I.check}</ui-checkbox-indicator>
  </ui-checkbox>`

export function shellMarkup(): string {
  return `
<div class="app-frame">
<ui-tabs id="main-tabs" default-value="clips" class="app-shell">
  <header class="titlebar glass-bar" data-tauri-drag-region="deep">
    <ui-tabs-list class="tabs" aria-label="Sections">
      ${TAB_ICONS('clips', 'Clips', I.video)}
      ${TAB_ICONS('settings', 'Settings', I.settings)}
      ${TAB_ICONS('cloudflare', 'Cloudflare R2', I.cloud)}
    </ui-tabs-list>
    <div class="titlebar-actions">
      <ui-button id="btn-titlebar-update" class="update-pill is-hidden" disabled pending-announcement="Downloading update">
        <button type="button">Update available</button>
      </ui-button>
      <div class="window-controls">
        <ui-button id="win-min" class="win-btn"><button type="button" aria-label="Minimize" title="Minimize">${I.minus}</button></ui-button>
        <ui-button id="win-close" class="win-btn win-close"><button type="button" aria-label="Close" title="Close to tray">${I.x}</button></ui-button>
      </div>
    </div>
  </header>

  <div id="clips-toolbar" class="clips-toolbar glass-bar">
    <div class="clips-toolbar-left">
      <span id="clips-summary" class="clips-summary">0 clips</span>
    </div>
    <div id="clips-actions-normal" class="clips-toolbar-actions">
      <ui-button id="btn-clips-select"><button type="button">Select clips</button></ui-button>
      <ui-button id="btn-clips-open-folder"><button type="button" title="Open clips folder in File Explorer">Open folder</button></ui-button>
    </div>
    <div id="clips-actions-select" class="clips-toolbar-actions is-hidden">
      <ui-button id="btn-clips-select-all"><button type="button">Select all</button></ui-button>
      <ui-button id="btn-clips-delete-bulk" class="btn-danger-solid" disabled><button type="button">Delete</button></ui-button>
      <ui-button id="btn-clips-cancel-select"><button type="button">Cancel</button></ui-button>
    </div>
  </div>

  <main class="workspace">
    <div class="content-scroll is-clips-tab">

      <ui-tabs-panel id="page-clips" value="clips" class="page clips-page">
        <div id="clips-empty" class="glass-card clips-empty is-hidden">
          ${I.playCard}
          <div class="clips-empty-title">No clips yet</div>
          <div id="clips-empty-hint" class="clips-empty-hint">Press F9 while playing to save a clip.</div>
          <ui-button id="btn-clips-empty-folder" class="btn-secondary"><button type="button">Open clips folder</button></ui-button>
        </div>
        <div id="clips-grid" class="clips-grid"></div>
      </ui-tabs-panel>

      <ui-tabs-panel id="page-settings" value="settings" class="page">
        <div class="pill-grid pill-grid-hotkey-len">
          <div class="glass-card pill-stack">
            <div class="pill-row-inner">
              <span class="pill-label" title="Global shortcut that saves the last seconds as a clip">Hotkey</span>
              <div class="pill-control space-between-control">
                <div class="hotkey-control">
                  <ui-button id="btn-hotkey" class="keycap"><button type="button" title="Click to change shortcut">F9</button></ui-button>
                </div>
              </div>
            </div>
            <span id="hotkey-hint" class="hint-text is-hidden">Esc cancels · Ctrl/Shift/Alt ok</span>
            <div id="hotkey-note" class="danger-note is-hidden"></div>
          </div>

          <ui-field class="glass-card pill-field" name="clip-seconds">
            <ui-field-label class="pill-label" title="How much gets saved before you press the shortcut">Clip length</ui-field-label>
            ${SLIDER('slider-seconds', 'Clip length', 'min="5" max="300" step="5" value="30"', 'val-seconds')}
          </ui-field>
        </div>

        <div class="pill-grid pill-grid-bitrate-codec">
          <ui-field class="glass-card pill-field" name="bitrate">
            <ui-field-label class="pill-label" title="Target video bitrate in Mbps — higher means a sharper image and larger clips">Bitrate</ui-field-label>
            ${SLIDER('slider-bitrate', 'Bitrate', 'min="2" max="150" step="1" value="2"', 'val-bitrate')}
          </ui-field>

          <ui-field class="glass-card pill-field" name="codec">
            <ui-field-label class="pill-label" title="HEVC (H.265) gives smaller files at the same quality; H.264 plays everywhere">Codec</ui-field-label>
            ${SEGMENTED(
              'seg-codec',
              'Video codec',
              [
                { value: 'h264', label: 'H.264' },
                { value: 'hevc', label: 'HEVC' },
              ],
              'hevc',
            )}
          </ui-field>
        </div>

        <div class="pill-grid pill-grid-2">
          <ui-field class="glass-card pill-field" name="fps">
            <ui-field-label class="pill-label" title="MP4 video: plays on Windows, iOS, Android and Discord">Frame rate</ui-field-label>
            ${SEGMENTED(
              'seg-fps',
              'Frame rate',
              [
                { value: '30', label: '30' },
                { value: '60', label: '60' },
                { value: '120', label: '120' },
              ],
              '30',
            )}
          </ui-field>

          <ui-field class="glass-card pill-field" name="max-height">
            <ui-field-label class="pill-label" title="Downscale 1440p/4K captures to save space; never upscales smaller monitors">Resolution</ui-field-label>
            ${SEGMENTED(
              'seg-res',
              'Resolution',
              [
                { value: '0', label: 'Native' },
                { value: '1080', label: '1080p' },
                { value: '720', label: '720p' },
              ],
              '720',
            )}
          </ui-field>
        </div>

        <div class="pill-grid pill-grid-capture-size">
          <ui-field class="glass-card pill-field" name="capture-mode">
            <ui-field-label class="pill-label" title="Record only while a fullscreen game is running, or continuously record the screen">Capture</ui-field-label>
            ${SEGMENTED(
              'seg-capture',
              'Capture mode',
              [
                { value: 'games', label: 'Games only' },
                { value: 'screen', label: 'Screen' },
              ],
              'games',
            )}
          </ui-field>

          <div class="glass-card pill-stack">
            <div class="pill-row-inner">
              <span class="pill-label" title="Approximate MP4 file size at your selected clip length and bitrate">Est. clip size</span>
              <div class="pill-control right-control">
                <span id="val-est-size" class="body-text">~8.2 MB</span>
              </div>
            </div>
          </div>
        </div>

        <div class="section-spacer"></div>

        <div class="audio-grid">
          <div class="glass-card audio-pill">
            <div class="audio-head">
              <span class="audio-title" title="The fullscreen game, detected automatically. When none is running, all audio goes here">Game</span>
              ${SWITCH('chk-game-audio', 'Game audio', 'name="game-audio"')}
            </div>
            <div class="audio-sub">Record game audio</div>
            ${SLIDER('slider-game-vol', 'Game volume', 'min="0" max="100" step="1" value="100"', 'val-game-vol')}
          </div>

          <div class="glass-card audio-pill">
            <div class="audio-head">
              <span class="audio-title" title="Everything else: Discord, music, browser">Desktop</span>
              ${SWITCH('chk-desktop-audio', 'Desktop audio', 'name="desktop-audio"')}
            </div>
            <div class="audio-sub">Record entire desktop audio</div>
            ${SLIDER('slider-desktop-vol', 'Desktop volume', 'min="0" max="100" step="1" value="100"', 'val-desktop-vol')}
          </div>

          <div class="glass-card audio-pill">
            <div class="audio-head">
              <span class="audio-title" title="Records your voice into the clip. You can also toggle it from the tray icon">Microphone</span>
              ${SWITCH('chk-mic-audio', 'Microphone audio', 'name="mic-audio"')}
            </div>
            <div class="audio-sub">Record microphone audio</div>
            ${SLIDER('slider-mic-vol', 'Microphone volume', 'min="0" max="200" step="1" value="100"', 'val-mic-vol')}
          </div>
        </div>

        <div id="row-mic-device" class="glass-card pill-row is-hidden">
          <ui-field class="pill-field pill-field-row" name="mic-device">
            <ui-field-label class="pill-label" title="Select which microphone to record">Input device</ui-field-label>
            <div class="pill-control mic-control">
              <ui-select id="sel-mic-device" aria-label="Input device" placeholder="Windows default">
                <ui-select-trigger><button type="button" class="select-input" aria-label="Input device"><ui-select-value></ui-select-value></button></ui-select-trigger>
                <ui-select-content class="select-popup" hidden>
                  <ui-select-list></ui-select-list>
                </ui-select-content>
                <template>
                  <ui-select-item class="select-item">
                    <ui-select-item-indicator class="select-item-indicator">${I.check}</ui-select-item-indicator>
                  </ui-select-item>
                </template>
              </ui-select>
              <ui-button id="btn-refresh-mics" class="btn-secondary"><button type="button" title="Search for connected microphones">Refresh</button></ui-button>
            </div>
          </ui-field>
        </div>

        <div class="section-spacer"></div>

        <div class="pill-grid pill-grid-sound-auto">
          <div class="glass-card pill-stack">
            <div class="pill-row-inner">
              <span class="pill-label" title="Plays a short sound when a clip is saved">Sound on save</span>
              <div class="pill-control">
                ${SLIDER('slider-sound-vol', 'Sound on save volume', 'min="0" max="100" step="1" value="100"', 'val-sound-vol')}
                <ui-button id="btn-test-sound" class="btn-secondary"><button type="button">Test sound</button></ui-button>
                ${SWITCH('chk-sound-on-save', 'Sound on save', 'name="sound-on-save"')}
              </div>
            </div>
          </div>

          <div class="glass-card pill-stack">
            <div class="pill-row-inner">
              <span class="pill-label" title="Starts the recorder in the tray when you sign in">Start with Windows</span>
              <div class="pill-control right-control">
                ${SWITCH('chk-autostart', 'Start with Windows', 'name="autostart"')}
              </div>
            </div>
          </div>
        </div>

        <div class="section-spacer"></div>

        <div class="glass-card pill-row">
          <span class="pill-label" title="Where saved clips are stored">Clip folder</span>
          <div class="pill-control path-control">
            <span id="txt-output-dir" class="path-text"></span>
            <ui-button id="btn-change-folder" class="btn-secondary"><button type="button">Change folder</button></ui-button>
          </div>
        </div>

        <div class="glass-card pill-row">
          <span class="pill-label" title="clip checks GitHub for new versions a few seconds after launch and every 6 hours">Updates</span>
          <div class="pill-control update-control">
            <span id="txt-update-version" class="update-version" title="Installed version">v0.1.10</span>
            <span id="txt-update-status" class="hint-text">Not checked yet</span>
            <ui-button id="btn-check-updates" class="btn-secondary"><button type="button">Check for updates</button></ui-button>
            <ui-button id="btn-quit" class="btn-danger"><button type="button">Quit clip</button></ui-button>
          </div>
        </div>
      </ui-tabs-panel>

      <ui-tabs-panel id="page-cloudflare" value="cloudflare" class="page">
        <div id="card-r2-invite-import" class="glass-card pill-row">
          <ui-field class="pill-field pill-field-row" name="r2-invite">
            <ui-field-label class="pill-label" title="Paste the clip-cf: invite code the bucket owner sent you">Friend invite</ui-field-label>
            <div class="pill-control invite-control">
              <ui-input class="share-input">
                <input id="inp-r2-invite" type="text" autocomplete="off" spellcheck="false" placeholder="Paste clip-cf:... invite code" />
              </ui-input>
              <ui-button id="btn-r2-import" class="btn-primary"><button type="button">Connect</button></ui-button>
            </div>
          </ui-field>
        </div>

        <div class="pill-grid pill-grid-share">
          <ui-field class="glass-card pill-field" name="share-url">
            <ui-field-label class="pill-label" title="Worker domain used to host and embed shared clips (e.g. https://clips.example.com)">Share URL</ui-field-label>
            <ui-input class="share-input">
              <input id="inp-share-url" type="url" autocomplete="off" spellcheck="false" placeholder="https://clips.yourdomain.com" />
            </ui-input>
          </ui-field>

          <ui-field class="glass-card pill-field" name="share-key">
            <ui-field-label class="pill-label" title="Secret UPLOAD_KEY configured on your Cloudflare Worker">Upload key</ui-field-label>
            <div class="pill-control share-key-control">
              <ui-password-input id="inp-share-key" name="upload-key" data-agent-secret>
                <input id="inp-share-key-input" type="password" autocomplete="off" spellcheck="false" placeholder="Secret upload key" />
                <ui-password-input-toggle>
                  <button type="button" aria-label="Show upload key"></button>
                </ui-password-input-toggle>
              </ui-password-input>
              <ui-button id="btn-clear-share-key" class="btn-secondary" disabled><button type="button" title="Remove the saved upload key">Clear</button></ui-button>
            </div>
          </ui-field>
        </div>

        <div class="glass-card pill-row">
          <span class="pill-label" title="Remove the saved Share URL and Upload key from this PC">Connection</span>
          <div class="pill-control disconnect-control">
            <span id="r2-connection-status" class="hint-text">Not connected</span>
            <ui-button id="btn-r2-disconnect" class="btn-secondary" disabled><button type="button" title="Forget the saved Share URL and Upload key">Disconnect</button></ui-button>
          </div>
        </div>

        <ui-meter id="r2-storage-meter" aria-label="R2 storage used" min="0" max="100" class="glass-card r2-storage-card">
          <div class="pill-row-inner">
            <span class="pill-label" title="Storage used by the clips in your Cloudflare R2 bucket">R2 storage</span>
            <div class="pill-control r2-storage-control">
              <span id="r2-storage-summary" class="r2-storage-summary">Not connected</span>
              <ui-button id="btn-r2-refresh" class="btn-secondary" disabled><button type="button" title="Refresh storage usage">Refresh</button></ui-button>
            </div>
          </div>
          <ui-meter-track class="r2-storage-track">
            <ui-meter-indicator class="r2-storage-bar"></ui-meter-indicator>
          </ui-meter-track>
          <span id="r2-storage-detail" class="r2-storage-detail">Connect Cloudflare R2 to see storage usage.</span>
        </ui-meter>

        <div class="glass-card pill-stack">
          <div class="pill-row-inner">
            <span class="pill-label" title="How long clips stay in R2 before they are deleted automatically">Auto-delete</span>
            <div class="pill-control">
              ${SEGMENTED(
                'seg-r2-ttl',
                'Auto-delete clips in R2 after',
                [
                  { value: '86400', label: '24 h' },
                  { value: '259200', label: '3 d' },
                  { value: '604800', label: '7 d' },
                  { value: '1209600', label: '14 d' },
                  { value: '2592000', label: '30 d' },
                  { value: '0', label: 'Never' },
                ],
                '86400',
              )}
            </div>
          </div>
          <span id="r2-ttl-hint" class="r2-hint">${'Applies only to your clips in R2: expired clips stop loading right away, and an hourly sweep deletes them.'}</span>
        </div>

        <div id="card-r2-invites" class="glass-card pill-stack is-hidden">
          <ui-field class="pill-field pill-field-row" name="friend-invite">
            <ui-field-label class="pill-label" title="Invite a friend to upload clips to your R2 bucket">Friend invites</ui-field-label>
            <div class="pill-control invite-create-control">
              <ui-input class="friend-label-input">
                <input id="inp-r2-friend-label" type="text" autocomplete="off" spellcheck="false" placeholder="Friend name" aria-label="Friend name" />
              </ui-input>
              <ui-select id="sel-r2-friend-quota" default-value="0" class="quota-select" aria-label="Storage limit for this friend">
                <ui-select-trigger><button type="button" class="select-input" aria-label="Storage limit for this friend"><ui-select-value></ui-select-value></button></ui-select-trigger>
                <ui-select-content class="select-popup" hidden>
                  <ui-select-item class="select-item" value="0">No limit</ui-select-item>
                  <ui-select-item class="select-item" value="1000000000">1 GB</ui-select-item>
                  <ui-select-item class="select-item" value="2000000000">2 GB</ui-select-item>
                  <ui-select-item class="select-item" value="5000000000">5 GB</ui-select-item>
                </ui-select-content>
              </ui-select>
              <ui-button id="btn-r2-create-invite" class="btn-primary"><button type="button">Create &amp; copy invite</button></ui-button>
            </div>
          </ui-field>
          <div id="r2-friends-list" class="r2-friends-list"></div>
        </div>

        <div class="glass-card pill-row">
          <span class="pill-label" title="Delete clips stored in R2; the .mp4 files on this PC stay">Clear R2</span>
          <div class="pill-control right-control clear-r2-control">
            <span id="r2-purge-hint" class="hint-text">Local .mp4 files on this PC stay safe.</span>
            <ui-button id="btn-r2-delete-mine" class="btn-danger-solid" disabled><button type="button">Delete my clips</button></ui-button>
            <ui-button id="btn-r2-delete-all" class="btn-danger-solid is-hidden" disabled><button type="button">Delete everybody's clips</button></ui-button>
          </div>
        </div>
      </ui-tabs-panel>

    </div>
  </main>

  <footer class="status-bar glass-bar">
    <div class="status-left">
      <span id="status-dot" class="status-dot"></span>
      <span id="status-text" class="status-text">Recording</span>
      <div id="status-toggle-wrap" class="status-toggle" title="Pause or resume recording">
        ${SWITCH('chk-status-enabled', 'Pause or resume recording')}
      </div>
      <ui-button id="btn-start-recorder" class="btn-primary is-hidden"><button type="button">Start recorder</button></ui-button>
      <span id="status-hotkey-hint" class="status-muted"></span>
    </div>
    <div class="status-right">
      <span id="status-meta" class="status-muted">0 clips</span>
    </div>
  </footer>
</ui-tabs>
</div>

<ui-dialog id="modal-rename" aria-label="Rename clip">
  <ui-dialog-backdrop hidden></ui-dialog-backdrop>
  <ui-dialog-content class="modal-card" aria-label="Rename clip" hidden keep-mounted initial-focus="#inp-rename-clip">
    <div class="modal-head">
      <div>
        <ui-dialog-title class="modal-title">Rename clip</ui-dialog-title>
        <div id="rename-clip-subtitle" class="modal-subtitle"></div>
      </div>
      <ui-dialog-close><button type="button" class="modal-close" aria-label="Close" title="Close (Esc)">✕</button></ui-dialog-close>
    </div>
    <div class="modal-body">
      <ui-field name="new-clip-name">
        <ui-field-label>Clip name</ui-field-label>
        <div class="rename-input-row">
          <ui-input>
            <input id="inp-rename-clip" type="text" autocomplete="off" spellcheck="false" />
          </ui-input>
          <span id="rename-clip-ext" class="rename-ext">.mp4</span>
        </div>
      </ui-field>
      <div id="rename-clip-error" class="danger-note rename-error is-hidden"></div>
    </div>
    <div class="modal-footer">
      <ui-dialog-close><button type="button" class="btn-secondary">Cancel</button></ui-dialog-close>
      <ui-dialog-close value="rename" action id="btn-rename-save"><button type="button" class="btn-primary">Save</button></ui-dialog-close>
    </div>
  </ui-dialog-content>
</ui-dialog>

<ui-alert-dialog id="modal-confirm" aria-label="Confirmation">
  <ui-alert-dialog-backdrop hidden></ui-alert-dialog-backdrop>
  <ui-alert-dialog-content class="modal-card" aria-label="Confirmation" hidden keep-mounted>
    <div class="modal-head">
      <div>
        <ui-alert-dialog-title id="modal-confirm-title" class="modal-title">Confirm</ui-alert-dialog-title>
        <div id="modal-confirm-subtitle" class="modal-subtitle"></div>
      </div>
      <ui-alert-dialog-close><button type="button" class="modal-close" aria-label="Close" title="Close (Esc)">✕</button></ui-alert-dialog-close>
    </div>
    <div id="modal-confirm-body" class="modal-body"></div>
    <div class="modal-footer">
      <ui-alert-dialog-close><button type="button" id="btn-confirm-cancel" class="btn-secondary">Cancel</button></ui-alert-dialog-close>
      <ui-alert-dialog-close value="confirm" action id="btn-confirm-confirm">
        <button type="button" id="btn-confirm-confirm-btn" class="btn-danger-solid">Delete</button>
      </ui-alert-dialog-close>
    </div>
  </ui-alert-dialog-content>
</ui-alert-dialog>

<ui-dialog id="modal-install" dismissible="false" aria-label="Install clip">
  <ui-dialog-backdrop hidden></ui-dialog-backdrop>
  <ui-dialog-content class="modal-card" aria-label="Install clip" hidden keep-mounted>
    <div class="modal-head">
      <div>
        <ui-dialog-title class="modal-title">Install clip</ui-dialog-title>
        <ui-dialog-description class="modal-subtitle">Choose where to install clip. Everything needed stays in this folder.</ui-dialog-description>
      </div>
    </div>
    <div class="modal-body">
      <ui-field name="install-dir">
        <ui-field-label>Install folder</ui-field-label>
        <div class="install-dir-row">
          <ui-input>
            <input id="inp-install-dir" type="text" autocomplete="off" spellcheck="false" />
          </ui-input>
          <ui-button id="btn-install-browse" class="btn-secondary"><button type="button">Change install folder</button></ui-button>
        </div>
      </ui-field>
      <div id="install-hint" class="hint-text install-hint">Defaults to %LocalAppData%\\Programs\\clip (standard per-user folder, no admin needed).</div>
      <label class="modal-check">${CHECKBOX('chk-install-shortcut', 'Add Start Menu shortcut', 'default-checked')}<span>Add Start Menu shortcut</span></label>
      <label class="modal-check">${CHECKBOX('chk-install-autostart', 'Start with Windows (installer)', 'default-checked')}<span>Start with Windows</span></label>
      <div id="install-error" class="danger-note is-hidden"></div>
    </div>
    <div class="modal-footer">
      <ui-button id="btn-install-exit" class="btn-secondary"><button type="button">Exit</button></ui-button>
      <ui-button id="btn-install-confirm" class="btn-primary"><button type="button">Install</button></ui-button>
    </div>
  </ui-dialog-content>
</ui-dialog>
`
}
