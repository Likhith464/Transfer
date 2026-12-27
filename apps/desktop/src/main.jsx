import React, { useState, useEffect, useCallback, useMemo, useRef } from 'react';
import { createRoot } from 'react-dom/client';
import { convertFileSrc, invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { open as openDialog } from '@tauri-apps/plugin-dialog';
import { openPath, revealItemInDir } from '@tauri-apps/plugin-opener';
import './style.css';

const isTauri = typeof window !== 'undefined' && !!window.__TAURI_INTERNALS__;
const PAGE_SIZE = 100;
const CATEGORIES = ['All', 'Photos', 'Videos', 'Screenshots', 'Apps', 'Documents'];

const DEMO_FILES = [
  { id: 'd1', name: 'IMG_20261227_101500.jpg', rel_path: 'DCIM/Camera/IMG_20261227_101500.jpg', category: 'Photos', app_name: null, size_bytes: 3_420_000, date_taken: '2026-12-27T10:15:00', already_synced: false, planned_dest_path: 'Media/2026/12 - December/Photos/IMG_20261227_101500.jpg', mime_kind: 'image' },
  { id: 'd2', name: 'VID_20261226_184012.mp4', rel_path: 'DCIM/Camera/VID_20261226_184012.mp4', category: 'Videos', app_name: null, size_bytes: 48_500_000, date_taken: '2026-12-26T18:40:12', already_synced: false, planned_dest_path: 'Media/2026/12 - December/Videos/VID_20261226_184012.mp4', mime_kind: 'video' },
  { id: 'd3', name: 'Screenshot_20261225-111500.png', rel_path: 'Pictures/Screenshots/Screenshot_20261225-111500.png', category: 'Screenshots', app_name: null, size_bytes: 420_000, date_taken: '2026-12-25T11:15:00', already_synced: true, planned_dest_path: 'Media/2026/12 - December/Screenshots/Screenshot_20261225-111500.png', mime_kind: 'image' },
  { id: 'd4', name: 'IMG-20261224-WA0008.jpg', rel_path: 'Android/media/com.whatsapp/WhatsApp/Media/WhatsApp Images/IMG-20261224-WA0008.jpg', category: 'Apps', app_name: 'WhatsApp', size_bytes: 680_000, date_taken: '2026-12-24', already_synced: false, planned_dest_path: 'Apps/WhatsApp/2026/12 - December/IMG-20261224-WA0008.jpg', mime_kind: 'image' },
  { id: 'd5', name: 'invoice_december.pdf', rel_path: 'Download/invoice_december.pdf', category: 'Documents', app_name: null, size_bytes: 195_000, date_taken: '2026-12-20', already_synced: false, planned_dest_path: 'Documents/invoice_december.pdf', mime_kind: 'pdf' },
];

function formatBytes(bytes = 0) {
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(2)} GB`;
  if (bytes >= 1e6) return `${(bytes / 1e6).toFixed(2)} MB`;
  if (bytes >= 1e3) return `${(bytes / 1e3).toFixed(1)} KB`;
  return `${bytes} B`;
}

function formatDate(iso) {
  if (!iso) return 'No date';
  return iso.replace('T', ' ').slice(0, 16);
}

function kindIcon(mimeKind) {
  if (mimeKind === 'image') return '🖼';
  if (mimeKind === 'video') return '🎬';
  if (mimeKind === 'audio') return '🎵';
  if (mimeKind === 'pdf') return '📕';
  return '📄';
}

function LazyThumb({ file, thumbState, onRequestThumb }) {
  const ref = useRef(null);
  const [hqLoaded, setHqLoaded] = useState(false);
  const fastSrc = thumbState?.fast;
  const hqSrc = thumbState?.hq;

  useEffect(() => {
    setHqLoaded(false);
  }, [hqSrc]);

  useEffect(() => {
    if ((file.mime_kind !== 'image' && file.mime_kind !== 'video') || thumbState !== undefined || !ref.current) return;
    const obs = new IntersectionObserver(
      (entries) => {
        if (entries[0]?.isIntersecting) {
          obs.disconnect();
          onRequestThumb(file.id, file.mime_kind);
        }
      },
      { rootMargin: '220px' },
    );
    obs.observe(ref.current);
    return () => obs.disconnect();
  }, [file.id, file.mime_kind, thumbState, onRequestThumb]);

  const hasFast = fastSrc && fastSrc !== 'SKIP';
  const hasHq = hqSrc && hqSrc !== 'SKIP';

  if (file.mime_kind === 'pdf') {
    return (
      <div className="thumb-box pdf-placeholder">
        <span className="pdf-badge">PDF</span>
        <div className="pdf-lines" aria-hidden="true">
          <span />
          <span />
          <span />
          <span />
        </div>
      </div>
    );
  }

  return (
    <div ref={ref} className="thumb-box">
      {!hasFast && !hasHq && <span className="thumb-icon">{kindIcon(file.mime_kind)}</span>}
      {hasFast && <img src={fastSrc} alt={file.name} className="thumb-layer" loading="lazy" />}
      {hasHq && (
        <img
          src={hqSrc}
          alt={file.name}
          className={'thumb-layer thumb-hq ' + (hqLoaded ? 'loaded' : '')}
          onLoad={() => setHqLoaded(true)}
          loading="lazy"
        />
      )}
    </div>
  );
}

function HoverPreviewPopover({ info, data, posterSrc, loading, videoProgress, onVideoProgress }) {
  if (!info) return null;
  const { file, anchor } = info;
  const isPdf = file.mime_kind === 'pdf';
  const popW = 340;
  const popH = isPdf ? 400 : 310;
  const vw = typeof window !== 'undefined' ? window.innerWidth : 1080;
  const vh = typeof window !== 'undefined' ? window.innerHeight : 760;

  let left = anchor.right + 12;
  if (left + popW > vw - 12) {
    left = Math.max(12, anchor.left - popW - 12);
  }
  let top = anchor.top;
  if (top + popH > vh - 12) {
    top = Math.max(12, vh - popH - 12);
  }

  const hasPoster = posterSrc && posterSrc !== 'SKIP';

  return (
    <aside className="hover-popover glass" style={{ left, top, width: popW }}>
      <div className={'hp-media ' + (isPdf ? 'pdf' : '')}>
        {loading && <span className="hp-status">Loading preview…</span>}
        {!loading && data?.too_large && (
          <div className="hp-large">
            {isPdf ? (
              <div className="pdf-lines" aria-hidden="true">
                <span />
                <span />
                <span />
                <span />
              </div>
            ) : hasPoster ? (
              <img src={posterSrc} alt={file.name} style={{ maxHeight: 150, borderRadius: 8 }} />
            ) : (
              <span className="thumb-icon big">🎬</span>
            )}
            <span className="hp-badge">
              {isPdf
                ? `Large PDF (${formatBytes(data.size_bytes)}) — click to preview`
                : `Large video (${formatBytes(data.size_bytes)}) — click to preview`}
            </span>
          </div>
        )}
        {!loading && !data?.too_large && data?.src && file.mime_kind === 'image' && (
          <img src={data.src} alt={file.name} />
        )}
        {!loading && !data?.too_large && data?.src && isPdf && (
          <iframe
            src={`${data.src}#toolbar=0&navpanes=0&scrollbar=0`}
            title={file.name}
            className="hp-pdf"
          />
        )}
        {!loading && !data?.too_large && data?.src && file.mime_kind === 'video' && (
          <>
            <video
              src={data.src}
              muted
              loop
              autoPlay
              playsInline
              onTimeUpdate={(e) => {
                const v = e.currentTarget;
                if (v.duration > 0) onVideoProgress((v.currentTime / v.duration) * 100);
              }}
            />
            <div className="hp-vid-bar">
              <div style={{ width: `${videoProgress}%` }} />
            </div>
          </>
        )}
        {!loading && !data?.too_large && !data?.src && (
          <span className="thumb-icon big">{kindIcon(file.mime_kind)}</span>
        )}
      </div>
      <div className="hp-meta">
        <b>{file.name}</b>
        <small>
          {data?.width && data?.height ? `${data.width}×${data.height} · ` : ''}
          {formatDate(file.date_taken)} · {formatBytes(file.size_bytes)}
        </small>
      </div>
    </aside>
  );
}

function App() {
  const [tab, setTab] = useState('Browse');
  const [dest, setDest] = useState(isTauri ? '' : 'D:\\PhoneSync');
  const [stateDbPath, setStateDbPath] = useState('');
  const [mode, setMode] = useState('copy');
  const [confirmCut, setConfirmCut] = useState(false);

  // Device + explorer state
  const [devices, setDevices] = useState([]);
  const [selectedDeviceId, setSelectedDeviceId] = useState('');
  const [deviceFiles, setDeviceFiles] = useState([]);
  const [usbModeLabel, setUsbModeLabel] = useState('');
  const [loadingFiles, setLoadingFiles] = useState(false);
  const [category, setCategory] = useState('All');
  const [hideSynced, setHideSynced] = useState(false);
  const [search, setSearch] = useState('');
  const [viewMode, setViewMode] = useState('grid');
  const [gridSize, setGridSize] = useState('large');
  const [visibleCount, setVisibleCount] = useState(PAGE_SIZE);
  const [selectedIds, setSelectedIds] = useState(() => new Set());
  const [thumbCache, setThumbCache] = useState({});
  const inflightThumbs = useRef(new Set());
  const isTransferringRef = useRef(false);

  const loadVersion = useRef(0);
  const planVersion = useRef(0);
  const currentLoader = useRef(null);
  const loadedDeviceIdRef = useRef('');

  // Hover-to-preview state (350ms debounce)
  const [hoverInfo, setHoverInfo] = useState(null);
  const [hoverData, setHoverData] = useState(null);
  const [hoverLoading, setHoverLoading] = useState(false);
  const [hoverVideoPct, setHoverVideoPct] = useState(0);
  const hoverTimerRef = useRef(null);
  const hoverTokenRef = useRef(0);
  const hoverCacheRef = useRef({});

  // Preview modal state
  const previewVersion = useRef(0);
  const [previewFile, setPreviewFile] = useState(null);
  const [previewSrc, setPreviewSrc] = useState(null);
  const [previewPath, setPreviewPath] = useState('');
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewError, setPreviewError] = useState('');

  // Bulk Sync All state
  const [limit, setLimit] = useState('');
  const [maxSizeMb, setMaxSizeMb] = useState('');
  const [separateScreenRec, setSeparateScreenRec] = useState(false);
  const [excludeWaSent, setExcludeWaSent] = useState(false);
  const [dryRun, setDryRun] = useState(null);
  const [previewBusy, setPreviewBusy] = useState(false);

  // Live progress + history + settings
  const [progress, setProgress] = useState({
    phase: 'idle',
    files_done: 0,
    total_files: 0,
    bytes_done: 0,
    total_bytes: 0,
    percent: 0,
    speed_mb_s: 0,
    current_file: '',
    message: null,
  });
  const [syncResult, setSyncResult] = useState(null);
  const [completedItems, setCompletedItems] = useState([]);
  const [history, setHistory] = useState([]);
  const [errorMsg, setErrorMsg] = useState('');
  const [heifCodecMissing, setHeifCodecMissing] = useState(false);
  const [opacity, setOpacity] = useState(45);
  const [solid, setSolid] = useState(false);
  const [autostart, setAutostart] = useState(false);
  const [popup, setPopup] = useState(null);
  const [leavingPopup, setLeavingPopup] = useState(null);
  const popupSequence = useRef(0);
  const destinationWrites = useRef(Promise.resolve());
  const editedDestination = useRef(null);

  useEffect(() => {
    if (!popup) return;
    const slide = setTimeout(() => setLeavingPopup(popup.id), 30_000);
    const remove = setTimeout(() => setPopup(current => current === popup ? null : current), 30_350);
    return () => {
      clearTimeout(slide);
      clearTimeout(remove);
    };
  }, [popup]);

  const activeDevice =
    devices.find((d) => d.id === selectedDeviceId) ||
    devices.find((d) => d.auth_state === 'ready') ||
    devices[0] ||
    null;
  const isIphone = activeDevice?.device_kind === 'iphone_ptp';

  useEffect(() => {
    if (isIphone && mode === 'cut') {
      setMode('copy');
      setConfirmCut(false);
    }
  }, [isIphone, mode]);

  const running = ['scanning', 'starting', 'transferring', 'verifying'].includes(progress.phase);

  // Approval covers one reviewed selection, mode, destination and device.
  useEffect(() => {
    setConfirmCut(false);
  }, [selectedIds, tab, mode, dest, activeDevice?.id, limit, maxSizeMb, separateScreenRec, excludeWaSent]);

  useEffect(() => {
    planVersion.current++;
    setDryRun(null);
  }, [dest, activeDevice?.id, mode, limit, maxSizeMb, separateScreenRec, excludeWaSent]);

  const changeDest = (value) => {
    setConfirmCut(false);
    setDryRun(null);
    planVersion.current++;
    editedDestination.current = value;
    setDest(value);
    // Preserve edit order even when the native store takes longer than a keystroke.
    if (isTauri) {
      destinationWrites.current = destinationWrites.current
        .then(() => invoke('save_destination', { destination: value }))
        .catch(err => setErrorMsg('Could not save the destination folder. ' + String(err)));
    }
    setDeviceFiles(prev => prev.map(f => ({ ...f, already_synced: false, planned_dest_path: null })));
  };

  const loadFiles = useCallback(
    async (devIdOverride, reason = 'manual', library = dest) => {
      if (isTransferringRef.current) {
        console.log('[list_device_files] blocked while transfer active; reason:', reason);
        return;
      }
      setErrorMsg('');
      if (!isTauri) {
        setDevices([
          {
            id: 'demo:1',
            display_name: 'Android device (demo)',
            transport: 'wpd_mtp',
            mode: 'file_transfer_mtp',
            auth_state: 'ready',
          },
        ]);
        setSelectedDeviceId('demo:1');
        loadedDeviceIdRef.current = 'demo:1';
        setUsbModeLabel('File Transfer (MTP)');
        setDeviceFiles(DEMO_FILES);
        return;
      }
      const version = ++loadVersion.current;
      setLoadingFiles(true);
      setSelectedIds(new Set());
      setDeviceFiles([]);
      previewVersion.current++;
      setPreviewFile(null);
      hoverTokenRef.current++;
      setHoverInfo(null);
      loadedDeviceIdRef.current = '';
      planVersion.current++;
      setDryRun(null);
      try {
        const list = await invoke('list_devices', { transport: 'auto' });
        if (version !== loadVersion.current || isTransferringRef.current) {
          console.log('[list_device_files] aborted after list_devices because transfer started; reason:', reason);
          return;
        }
        setDevices(list);
        const target =
          devIdOverride ||
          list.find((d) => d.id === selectedDeviceId)?.id ||
          list.find((d) => d.auth_state === 'ready')?.id ||
          list[0]?.id ||
          '';
        setSelectedDeviceId(target);
        if (!target || list.find((d) => d.id === target)?.auth_state !== 'ready') {
          setDeviceFiles([]);
          setUsbModeLabel('');
          loadedDeviceIdRef.current = '';
          return;
        }
        console.log('[list_device_files] triggered by:', reason, { deviceId: target });
        const res = await invoke('list_device_files', {
          deviceId: target,
          transport: 'auto',
          dest: library.trim(),
          excludeWhatsappSent: excludeWaSent,
          separateScreenRecordings: separateScreenRec,
        });
        if (version !== loadVersion.current || isTransferringRef.current) return;
        loadedDeviceIdRef.current = target;
        setUsbModeLabel(res.usb_mode_label);
        setDeviceFiles(res.files);
        setThumbCache({});
        inflightThumbs.current.clear();
        hoverCacheRef.current = {};
        setHoverInfo(null);
        setSelectedIds(new Set());
        setVisibleCount(PAGE_SIZE);
      } catch (err) {
        if (version === loadVersion.current) setErrorMsg(String(err));
      } finally {
        if (version === loadVersion.current) setLoadingFiles(false);
      }
    },
    [selectedDeviceId, dest, excludeWaSent, separateScreenRec],
  );

  currentLoader.current = loadFiles;

  const refreshHistory = useCallback(async () => {
    if (!isTauri) return;
    invoke('get_history', { limit: 30 }).then(setHistory).catch(console.error);
  }, []);

  useEffect(() => {
    if (!isTauri) {
      loadFiles(undefined, 'initial-mount');
      return;
    }
    invoke('get_app_info')
      .then((info) => {
        const initialDest = editedDestination.current ?? info.default_dest;
        setDest(initialDest);
        setStateDbPath(info.state_db_path);
        setAutostart(info.autostart_enabled);
        currentLoader.current(undefined, 'initial-mount', initialDest);
      })
      .catch(err => setErrorMsg(String(err)));
    refreshHistory();

    const unlisteners = [];
    listen('sync-progress', (ev) => setProgress(ev.payload)).then((u) => unlisteners.push(u));
    listen('sync-error', (ev) => {
      const { file, error } = ev.payload || {};
      const detail = file ? `${file}: ${error}` : String(error || 'Transfer failed');
      setErrorMsg(detail);
    }).then((u) => unlisteners.push(u));
    listen('sync-item-completed', (ev) => {
      setCompletedItems((prev) => [...prev, ev.payload]);
    }).then((u) => unlisteners.push(u));
    listen('usb-device-ready', (ev) => {
      if (isTransferringRef.current) {
        console.log('[usb-device-ready] ignored while transfer active:', ev.payload?.device_id);
        return;
      }
      setPopup({ ...ev.payload, id: ++popupSequence.current });
      if (ev.payload?.device_id && ev.payload.device_id !== loadedDeviceIdRef.current) {
        currentLoader.current(ev.payload.device_id, 'usb-device-ready-new-device');
      }
    }).then((u) => unlisteners.push(u));
    listen('usb-toast-activated', (ev) => {
      if (isTransferringRef.current) {
        console.log('[usb-toast-activated] ignored while transfer active:', ev.payload?.device_id);
        return;
      }
      setSelectedDeviceId(ev.payload.device_id);
      setTab('Browse');
      if (ev.payload?.device_id && ev.payload.device_id !== loadedDeviceIdRef.current) {
        currentLoader.current(ev.payload.device_id, 'usb-toast-activated-new-device');
      }
    }).then((u) => unlisteners.push(u));

    return () => {
      if (hoverTimerRef.current) clearTimeout(hoverTimerRef.current);
      unlisteners.forEach((fn) => fn());
    };
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  const requestThumbnail = useCallback(async (fileId, mimeKind = 'image') => {
    if (!isTauri || isTransferringRef.current || inflightThumbs.current.has(fileId)) return;
    const version = loadVersion.current;
    inflightThumbs.current.add(fileId);
    setThumbCache((prev) => ({ ...prev, [fileId]: { fast: null, hq: null } }));

    // 1. Instant MTP placeholder thumbnail if device exposes WPD_RESOURCE_THUMBNAIL.
    invoke('get_fast_thumbnail', { fileId })
      .then((fastPath) => {
        if (version === loadVersion.current && fastPath) {
          setThumbCache((prev) => ({
            ...prev,
            [fileId]: { ...(prev[fileId] || {}), fast: convertFileSrc(fastPath) },
          }));
        }
      })
      .catch(() => {});

    // Videos use only the instant MTP thumbnail poster (avoid pulling large clips on scroll).
    if (mimeKind !== 'image') {
      setThumbCache((prev) => ({
        ...prev,
        [fileId]: { ...(prev[fileId] || {}), hq: 'SKIP' },
      }));
      return;
    }

    // 2. Smoothly upgrade photos to crisp 480px JPEG thumbnail (WIC for HEIC/HEIF; max 2 concurrent).
    try {
      const res = await invoke('get_hq_thumbnail', { fileId });
      if (version !== loadVersion.current) return;
      const hqPath = typeof res === 'string' ? res : res?.path;
      if (res?.codec_missing) setHeifCodecMissing(true);
      if (hqPath) {
        setThumbCache((prev) => ({
          ...prev,
          [fileId]: { ...(prev[fileId] || {}), hq: convertFileSrc(hqPath) },
        }));
      } else {
        setThumbCache((prev) => ({
          ...prev,
          [fileId]: { ...(prev[fileId] || {}), hq: 'SKIP' },
        }));
      }
    } catch (err) {
      if (version !== loadVersion.current) return;
      const msg = String(err);
      if (msg.includes('transfer_in_progress') || msg.toLowerCase().includes('cancelled')) {
        inflightThumbs.current.delete(fileId);
        return;
      }
      if (msg.includes('heif_codec_missing')) setHeifCodecMissing(true);
      setThumbCache((prev) => ({
        ...prev,
        [fileId]: { ...(prev[fileId] || {}), hq: 'SKIP' },
      }));
    }
  }, []);

  const cancelHover = useCallback(() => {
    if (hoverTimerRef.current) {
      clearTimeout(hoverTimerRef.current);
      hoverTimerRef.current = null;
    }
    hoverTokenRef.current += 1;
    setHoverInfo(null);
    setHoverData(null);
    setHoverLoading(false);
    setHoverVideoPct(0);
  }, []);

  const scheduleHover = useCallback((file, event) => {
    if (isTransferringRef.current) return;
    if (hoverTimerRef.current) clearTimeout(hoverTimerRef.current);
    const rect = event.currentTarget.getBoundingClientRect();
    const token = ++hoverTokenRef.current;
    hoverTimerRef.current = setTimeout(async () => {
      if (hoverTokenRef.current !== token) return;
      setHoverInfo({ file, anchor: rect });
      setHoverVideoPct(0);

      if (hoverCacheRef.current[file.id]) {
        setHoverData(hoverCacheRef.current[file.id]);
        setHoverLoading(false);
        return;
      }

      if (!isTauri) {
        const demo = {
          src: null,
          too_large:
            (file.mime_kind === 'video' && file.size_bytes > 40_000_000) ||
            (file.mime_kind === 'pdf' && file.size_bytes > 25_000_000),
          size_bytes: file.size_bytes,
          width: file.mime_kind === 'image' ? 4032 : null,
          height: file.mime_kind === 'image' ? 3024 : null,
        };
        setHoverData(demo);
        setHoverLoading(false);
        return;
      }

      setHoverLoading(true);
      setHoverData(null);
      try {
        const res = await invoke('get_hover_preview', { fileId: file.id });
        if (hoverTokenRef.current !== token) return;
        if (res.codec_missing) setHeifCodecMissing(true);
        const payload = {
          src: res.path ? convertFileSrc(res.path) : null,
          too_large: res.too_large,
          size_bytes: res.size_bytes,
          width: res.width,
          height: res.height,
          fallback_thumbnail: !!res.fallback_thumbnail,
          codec_missing: !!res.codec_missing,
        };
        hoverCacheRef.current[file.id] = payload;
        setHoverData(payload);
      } catch (err) {
        if (hoverTokenRef.current === token) {
          const msg = String(err);
          if (msg.includes('transfer_in_progress') || msg.toLowerCase().includes('cancelled')) {
            setHoverInfo(null);
            setHoverData(null);
          } else {
            setHoverData({ src: null, too_large: false, size_bytes: file.size_bytes });
          }
        }
      } finally {
        if (hoverTokenRef.current === token) setHoverLoading(false);
      }
    }, 350);
  }, []);

  const openPreviewModal = async (file) => {
    const version = ++previewVersion.current;
    setPreviewFile(file);
    setPreviewSrc(null);
    setPreviewPath('');
    setPreviewError('');
    if (!isTauri) {
      setPreviewLoading(false);
      return;
    }
    if (file.mime_kind !== 'image' && file.mime_kind !== 'video' && file.mime_kind !== 'pdf') {
      setPreviewLoading(false);
      return;
    }
    setPreviewLoading(true);
    try {
      const res = await invoke('get_file_preview', { fileId: file.id, thumbnail: false });
      if (version !== previewVersion.current) return;
      const localPath = typeof res === 'string' ? res : res?.path;
      if (res?.codec_missing) setHeifCodecMissing(true);
      setPreviewPath(localPath);
      setPreviewSrc(convertFileSrc(localPath));
    } catch (err) {
      if (version === previewVersion.current) setPreviewError(String(err));
    } finally {
      if (version === previewVersion.current) setPreviewLoading(false);
    }
  };

  const categoryCounts = useMemo(() => {
    const counts = { All: 0, Photos: 0, Videos: 0, Screenshots: 0, Apps: 0, Documents: 0 };
    for (const f of deviceFiles) {
      if (hideSynced && f.already_synced) continue;
      counts.All += 1;
      if (counts[f.category] != null) counts[f.category] += 1;
    }
    return counts;
  }, [deviceFiles, hideSynced]);

  const filteredFiles = useMemo(() => {
    const q = search.trim().toLowerCase();
    return deviceFiles.filter((f) => {
      if (hideSynced && f.already_synced) return false;
      if (category !== 'All' && f.category !== category) return false;
      if (q) {
        const hay = `${f.name} ${f.rel_path} ${f.app_name || ''}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
  }, [deviceFiles, hideSynced, category, search]);

  const visibleFiles = filteredFiles.slice(0, visibleCount);

  const selectedSummary = useMemo(() => {
    let count = 0;
    let bytes = 0;
    for (const f of deviceFiles) {
      if (selectedIds.has(f.id)) {
        count += 1;
        bytes += f.size_bytes;
      }
    }
    return { count, bytes };
  }, [deviceFiles, selectedIds]);

  const toggleSelect = (id, ev) => {
    ev.stopPropagation();
    setConfirmCut(false);
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const selectVisible = () => {
    setConfirmCut(false);
    setSelectedIds((prev) => {
      const next = new Set(prev);
      visibleFiles.forEach((f) => next.add(f.id));
      return next;
    });
  };

  const handleBrowseDest = async () => {
    if (!isTauri) return;
    const chosen = await openDialog({ directory: true, multiple: false, defaultPath: dest });
    if (typeof chosen === 'string' && chosen.trim()) changeDest(chosen);
  };

  const handleOpenFolder = async () => {
    if (!isTauri || !syncResult?.session_id) return;
    setErrorMsg('');
    try {
      await invoke('open_transfer_folder', { sessionId: syncResult.session_id });
    } catch (err) {
      setErrorMsg(`Could not open folder: ${err}`);
    }
  };

  const handleRevealFile = async (absPath) => {
    if (!absPath || !isTauri) return;
    try {
      await revealItemInDir(absPath);
    } catch (err) {
      setErrorMsg(`Could not reveal file: ${err}`);
    }
  };

  // The final report is authoritative even if progress events were throttled.
  const finishProgress = (report) => {
    setConfirmCut(false);
    setDryRun(null);
    const failed = report.files_failed > 0 || report.errors?.length > 0;
    const ok = !failed && ['completed', 'paused'].includes(report.status);
    const message = report.errors?.join(' | ') || (report.status === 'interrupted' ? 'Transfer interrupted. Refresh to check completed files.' : report.status);
    if (!ok) setErrorMsg(message);
    setProgress(p => ({
      ...p, phase: ok ? 'complete' : failed ? 'failed' : 'cancelled',
      percent: ok ? 100 : p.percent, message,
      files_done: report.files_copied + report.files_deduped,
      current_file: ok ? 'Complete' : p.current_file,
    }));
    return ok;
  };

  const runSelectedTransfer = async (ids, transferMode = mode, confirmed = confirmCut) => {
    if (!ids.length || loadingFiles || previewBusy || isTransferringRef.current) return;
    if (transferMode === 'cut' && !confirmed) return;
    setErrorMsg('');
    setSyncResult(null);
    setCompletedItems([]);
    if (!isTauri) {
      setProgress({
        phase: 'complete',
        files_done: ids.length,
        total_files: ids.length,
        bytes_done: selectedSummary.bytes,
        total_bytes: selectedSummary.bytes,
        percent: 100,
        speed_mb_s: 0,
        current_file: 'Demo transfer complete',
        message: 'completed',
      });
      return;
    }
    const uniqueIds = [...new Set(ids)];
    const requested = new Set(uniqueIds);
    const selectedFiles = deviceFiles.filter((f) => requested.has(f.id));
    if (selectedFiles.length !== requested.size || loadedDeviceIdRef.current !== activeDevice?.id) {
      setErrorMsg('Selection changed. Refresh the device and try again.');
      return;
    }
    const firstFileName = selectedFiles[0]?.name || '';
    const selectedBytes = selectedFiles.reduce((acc, f) => acc + (f.size_bytes || 0), 0);
    setProgress({
      phase: 'transferring',
      files_done: 0,
      total_files: uniqueIds.length,
      bytes_done: 0,
      total_bytes: selectedBytes,
      percent: 0,
      speed_mb_s: 0,
      current_file: firstFileName
        ? `Copying ${firstFileName}...`
        : `Copying ${uniqueIds.length} file(s)...`,
      message: null,
    });
    isTransferringRef.current = true;
    try {
      const report = await invoke('transfer_selected_files', {
        request: {
          file_ids: uniqueIds,
          dest,
          mode: transferMode,
          device_id: activeDevice?.id || null,
          transport: 'auto',
          separate_screen_recordings: separateScreenRec,
          confirm_delete: transferMode === 'cut' ? confirmed : false,
        },
      });
      setSyncResult(report);
      const ok = finishProgress(report);
      if (ok) {
        const copiedSet = new Set(report.plan.items.filter(item => item.action === 'copy').map(item => item.source_identity));
        setDeviceFiles(prev => prev.flatMap(f => {
          if (!copiedSet.has(f.id)) return [f];
          if (transferMode === 'cut' && report.files_deleted === copiedSet.size) return [];
          return [{ ...f, already_synced: true }];
        }));
        setSelectedIds(new Set());
        if (copiedSet.size !== requested.size) {
          setErrorMsg('Some selections were already synced or excluded. Refresh to review the current files.');
        }
      }
      refreshHistory();
    } catch (err) {
      const msg = String(err);
      setErrorMsg(msg);
      setProgress((p) => ({ ...p, phase: 'failed', message: msg }));
    } finally {
      setConfirmCut(false);
      isTransferringRef.current = false;
    }
  };

  const buildBulkRequest = () => ({
    dest,
    device_id: activeDevice?.id || null,
    mode,
    transport: 'auto',
    limit: limit ? Math.max(1, parseInt(limit, 10) || 0) || null : null,
    max_size_mb: maxSizeMb ? Math.max(1, parseInt(maxSizeMb, 10) || 0) || null : null,
    exclude_whatsapp_sent: excludeWaSent,
    separate_screen_recordings: separateScreenRec,
    confirm_delete: mode === 'cut' ? confirmCut : false,
  });

  const handleBulkDryRun = async () => {
    setErrorMsg('');
    setConfirmCut(false);
    if (!isTauri) return;
    const version = ++planVersion.current;
    setDryRun(null);
    setPreviewBusy(true);
    try {
      const res = await invoke('run_dry_run', { request: buildBulkRequest() });
      if (version === planVersion.current) setDryRun(res);
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setPreviewBusy(false);
    }
  };

  const handleBulkStart = async () => {
    if (!dryRun || previewBusy || loadingFiles || isTransferringRef.current || (mode === 'cut' && !confirmCut)) return;
    const request = {
      ...buildBulkRequest(),
      device_id: dryRun.report.device_id,
      reviewed_ids: dryRun.report.plan.items.filter(item => item.action === 'copy').map(item => item.source_identity),
    };
    setDryRun(null);
    setErrorMsg('');
    setSyncResult(null);
    setCompletedItems([]);
    setTab('Progress');
    setProgress({
      phase: 'scanning',
      files_done: 0,
      total_files: 0,
      bytes_done: 0,
      total_bytes: 0,
      percent: 0,
      speed_mb_s: 0,
      current_file: 'Scanning device…',
      message: null,
    });
    isTransferringRef.current = true;
    try {
      const report = await invoke('start_sync', { request });
      setSyncResult(report);
      finishProgress(report);
      setSelectedIds(new Set());
      loadedDeviceIdRef.current = '';
      setDeviceFiles([]);
      refreshHistory();
    } catch (err) {
      const msg = String(err);
      setErrorMsg(msg);
      setProgress((p) => ({ ...p, phase: 'failed', message: msg }));
    } finally {
      setConfirmCut(false);
      isTransferringRef.current = false;
    }
  };

  const handleCancelSync = async () => {
    if (isTauri) await invoke('cancel_sync').catch(console.error);
  };

  const handleToggleAutostart = async (next) => {
    setAutostart(next);
    if (!isTauri) return;
    try {
      setAutostart(await invoke('toggle_autostart', { enabled: next }));
    } catch (err) {
      setErrorMsg(String(err));
      setAutostart(!next);
    }
  };


  const renderToggle = (label, on, fn) => (
    <button
      className={'toggle ' + (on ? 'on' : '')}
      role="switch"
      aria-label={label}
      aria-checked={on}
      onClick={() => fn(!on)}
    >
      <span />
    </button>
  );

  return (
    <div className={'shell ' + (solid ? 'solid' : '')} style={{ '--tint': opacity / 100 }}>
      <header>
        <b className="brand">Transfer<span>.</span></b>
        <div className="top-tabs">
          {['Browse', 'Sync All', 'Progress', 'History', 'Settings'].map((t) => (
            <button
              key={t}
              className={tab === t ? 'active' : ''}
              onClick={() => {
                setTab(t);
                if (t === 'Browse' && !running && !loadingFiles && !loadedDeviceIdRef.current) loadFiles(undefined, 'return-to-browse');
                if (t === 'History') refreshHistory();
              }}
            >
              {t}
            </button>
          ))}
        </div>
      </header>

      {errorMsg && (
        <div className="warn banner error-banner" role="alert">
          <span>{errorMsg}</span>
          <button className="chip" aria-label="Dismiss error" onClick={() => setErrorMsg('')}>×</button>
        </div>
      )}

      {heifCodecMissing && (
        <div className="warn banner error-banner" role="status">
          <span>Install free &apos;HEIF Image Extensions&apos; from Microsoft Store for full-res HEIC previews.</span>
          <button className="chip" aria-label="Dismiss HEIF notice" onClick={() => setHeifCodecMissing(false)}>×</button>
        </div>
      )}

      {tab === 'Browse' && (
        <div className="explorer">
          <aside className="sidebar">
            <section className="glass device-card">
              <div className="device-head">
                <b>{activeDevice ? activeDevice.display_name : 'No phone'}</b>
                <button className="chip" onClick={() => loadFiles(undefined, 'manual-refresh')} disabled={loadingFiles || running}>
                  {loadingFiles ? '…' : '↻'}
                </button>
              </div>
              <span className={'badge ' + (activeDevice?.auth_state === 'ready' ? 'ok' : '')}>
                {isIphone
                  ? 'iPhone · Photo Transfer (PTP)'
                  : usbModeLabel || (activeDevice ? activeDevice.auth_state : 'Disconnected')}
              </span>
              {isIphone && (
                <small>iOS only exposes Photos &amp; Videos over USB.</small>
              )}
              {activeDevice?.auth_state !== 'ready' && activeDevice?.status_message && (
                <small className="warn">{activeDevice.status_message}</small>
              )}
            </section>

            <div className="cat-list">
              {CATEGORIES.map((c) => (
                <button
                  key={c}
                  className={'cat-item ' + (category === c ? 'active' : '')}
                  onClick={() => {
                    setCategory(c);
                    setVisibleCount(PAGE_SIZE);
                  }}
                >
                  <span>{c}</span>
                  <small>{categoryCounts[c] ?? 0}</small>
                </button>
              ))}
            </div>

            <div className="sidebar-toggle">
              <span>Hide already synced</span>
              {renderToggle('Hide already synced', hideSynced, setHideSynced)}
            </div>

            <div className="sidebar-actions">
              <button className="chip" onClick={selectVisible} disabled={!visibleFiles.length}>
                Select shown
              </button>
              <button
                className="chip"
                onClick={() => setSelectedIds(new Set())}
                disabled={!selectedIds.size}
              >
                Clear ({selectedIds.size})
              </button>
            </div>
          </aside>

          <section className="browser-main">
            <div className="browser-bar">
              <input
                type="search"
                placeholder="Search filenames, folders, or apps…"
                value={search}
                onChange={(e) => {
                  setSearch(e.target.value);
                  setVisibleCount(PAGE_SIZE);
                }}
              />
              <div className="view-switch">
                <button className={viewMode === 'grid' ? 'active' : ''} onClick={() => setViewMode('grid')}>
                  Grid
                </button>
                <button className={viewMode === 'list' ? 'active' : ''} onClick={() => setViewMode('list')}>
                  List
                </button>
              </div>
              {viewMode === 'grid' && (
                <div className="view-switch">
                  <button className={gridSize === 'compact' ? 'active' : ''} onClick={() => setGridSize('compact')}>
                    Compact
                  </button>
                  <button className={gridSize === 'large' ? 'active' : ''} onClick={() => setGridSize('large')}>
                    Large
                  </button>
                </div>
              )}
              <small className="count-label">
                {visibleFiles.length} / {filteredFiles.length}
              </small>
            </div>

            {loadingFiles && (
              <div className="glass empty-state">
                <b>Scanning device files…</b>
                <small>Reading paths and checking SQLite synced status.</small>
              </div>
            )}

            {!loadingFiles && !filteredFiles.length && (
              <div className="glass empty-state">
                <b>
                  {activeDevice?.auth_state === 'ready'
                    ? 'No matching files'
                    : activeDevice?.status_message
                      ? activeDevice.status_message
                      : 'Connect your Android or iPhone device'}
                </b>
                <small>
                  {activeDevice?.auth_state === 'ready'
                    ? 'Try clearing search or turning off "Hide already synced".'
                    : isIphone
                      ? 'Keep your iPhone unlocked while Photos & Videos load.'
                      : 'Enable USB Debugging (ADB) or unlock in File / Photo Transfer mode.'}
                </small>
              </div>
            )}

            {!loadingFiles && viewMode === 'grid' && filteredFiles.length > 0 && (
              <div className={'file-grid ' + gridSize}>
                {visibleFiles.map((f) => {
                  const checked = selectedIds.has(f.id);
                  return (
                    <div
                      key={f.id}
                      className={'file-card glass ' + (checked ? 'selected' : '')}
                      onClick={() => { cancelHover(); openPreviewModal(f); }}
                      onMouseEnter={(e) => scheduleHover(f, e)}
                      onMouseLeave={cancelHover}
                    >
                      <div className="thumb-wrap">
                        <LazyThumb file={f} thumbState={thumbCache[f.id]} onRequestThumb={requestThumbnail} />
                      </div>
                      <div className="file-footer">
                        <div className="footer-top">
                          <button
                            className={'check-dot inline ' + (checked ? 'on' : '')}
                            aria-label={`Select ${f.name}`}
                            onClick={(e) => toggleSelect(f.id, e)}
                          >
                            {checked ? '✓' : ''}
                          </button>
                          <b title={f.name}>{f.name}</b>
                          {f.already_synced && <span className="synced-dot" title="Already synced">✓</span>}
                        </div>
                        <small>{formatDate(f.date_taken)} · {formatBytes(f.size_bytes)}{f.app_name ? ` · ${f.app_name}` : ''}</small>
                      </div>
                    </div>
                  );
                })}
              </div>
            )}

            {!loadingFiles && viewMode === 'list' && filteredFiles.length > 0 && (
              <div className="file-list glass">
                {visibleFiles.map((f) => {
                  const checked = selectedIds.has(f.id);
                  return (
                    <div
                      key={f.id}
                      className={'file-row ' + (checked ? 'selected' : '')}
                      onClick={() => openPreviewModal(f)}
                    >
                      <input
                        type="checkbox"
                        checked={checked}
                        onClick={(e) => e.stopPropagation()}
                        onChange={(e) => toggleSelect(f.id, e)}
                      />
                      <span className="row-icon">{kindIcon(f.mime_kind)}</span>
                      <div className="row-name">
                        <b>{f.name}</b>
                        <small>{f.planned_dest_path || f.rel_path}</small>
                      </div>
                      <small className="row-date">{formatDate(f.date_taken)}</small>
                      <small className="row-size">{formatBytes(f.size_bytes)}</small>
                      {f.already_synced && <span className="synced-pill inline">✓ Synced</span>}
                    </div>
                  );
                })}
              </div>
            )}

            {filteredFiles.length > visibleCount && (
              <div className="load-more">
                <button onClick={() => setVisibleCount((n) => n + PAGE_SIZE)}>
                  Load More ({filteredFiles.length - visibleCount} remaining)
                </button>
              </div>
            )}
          </section>
        </div>
      )}

      {tab === 'Sync All' && (
        <main className="narrow">
          <h1>Sync everything.</h1>
          <p>Full batch dry-run plan with optional safety caps.</p>
          <section className="glass">
            <b>Destination folder</b>
            <div className="field-row">
              <input type="text" value={dest} onChange={(e) => changeDest(e.target.value)} />
              <button onClick={handleBrowseDest} disabled={!isTauri}>Browse…</button>
            </div>
          </section>
          <div className="segment">
            <span style={{ transform: mode === 'cut' ? 'translateX(100%)' : 'none' }} />
            {['copy', 'cut'].map((m) => (
              <button
                key={m}
                disabled={m === 'cut' && isIphone}
                title={m === 'cut' && isIphone ? 'Cut mode is not supported on iPhone PTP' : undefined}
                onClick={() => {
                  if (m === 'cut' && isIphone) return;
                  setMode(m);
                  setConfirmCut(false);
                }}
              >
                {m === 'copy' ? 'Copy files (safe)' : 'Cut / Move files'}
              </button>
            ))}
          </div>
          <section className="glass">
            <div className="stats tight">
              <label className="mini-field">
                <small>Limit files (--limit)</small>
                <input type="number" min="1" placeholder="All" value={limit} onChange={(e) => setLimit(e.target.value)} />
              </label>
              <label className="mini-field">
                <small>Max file size MB (--max-size)</small>
                <input type="number" min="1" placeholder="Unlimited" value={maxSizeMb} onChange={(e) => setMaxSizeMb(e.target.value)} />
              </label>
            </div>
            <div className="line">
              <span>Separate Screen Recordings</span>
              {renderToggle('Separate Screen Recordings', separateScreenRec, setSeparateScreenRec)}
            </div>
            <div className="line">
              <span>Exclude WhatsApp Sent/</span>
              {renderToggle('Exclude WhatsApp Sent', excludeWaSent, setExcludeWaSent)}
            </div>
          </section>
          <button className="primary" disabled={!isTauri || loadingFiles || previewBusy || running} onClick={handleBulkDryRun}>
            {previewBusy ? 'Scanning…' : 'Generate Dry-Run Tree'}
          </button>
          {dryRun && (
            <>
              <section className="glass">
                <b>Before & After tree</b>
                <pre className="tree">{dryRun.tree_text}</pre>
              </section>
              {mode === 'cut' && (
                <label className="warn check-row">
                  <input type="checkbox" checked={confirmCut} onChange={(e) => setConfirmCut(e.target.checked)} />
                  <span>Confirm deleting verified originals after BLAKE3 match and SQLite commit.</span>
                </label>
              )}
              <button className="primary" disabled={!dryRun.report.plan.summary.to_copy || previewBusy || loadingFiles || running || (mode === 'cut' && !confirmCut)} onClick={handleBulkStart}>
                Start Sync All ({dryRun.report.plan.summary.to_copy} files) →
              </button>
            </>
          )}
        </main>
      )}

      {tab === 'Progress' && (
        <main className="narrow">
          <h1>{progress.phase === 'complete' ? 'All done.' : progress.phase === 'cancelled' ? 'Transfer interrupted.' : progress.phase === 'failed' ? 'Transfer failed.' : 'On the move.'}</h1>
          <p>{progress.phase} · {progress.speed_mb_s > 0 ? `${progress.speed_mb_s.toFixed(1)} MB/s` : '0.0 MB/s'}</p>
          <section className="glass">
            <strong className="percent">{Math.round(progress.percent)}%</strong>
            <div className="track"><div style={{ width: `${progress.percent}%` }} /></div>
            <p>{formatBytes(progress.bytes_done)} / {formatBytes(progress.total_bytes)} · {progress.files_done} / {progress.total_files} files</p>
            <small className="mono">{progress.current_file || 'Waiting…'}</small>
            {progress.phase === 'failed' && progress.message && (
              <small className="warn">{progress.message}</small>
            )}
          </section>
          <div className="toolbar">
            <button disabled={!running} onClick={handleCancelSync}>Cancel safely</button>
            {progress.phase === 'complete' && (
              <button className="primary compact" onClick={handleOpenFolder} disabled={!isTauri || !syncResult?.session_id}>
                Open Folder in Explorer
              </button>
            )}
            <button disabled={running} onClick={() => { setTab('Browse'); if (!loadedDeviceIdRef.current) loadFiles(undefined, 'return-to-browse'); }}>Back to Browse</button>
          </div>
          {syncResult && (
            <section className="glass">
              <b>Summary ({syncResult.status})</b>
              <small>{syncResult.files_copied} copied · {syncResult.files_deduped} deduplicated · {syncResult.files_deleted} deleted · {syncResult.files_failed} failed</small>
              {syncResult.errors?.length > 0 && (
                <small className="warn">{syncResult.errors.join(' | ')}</small>
              )}
            </section>
          )}
          {completedItems.length > 0 && (
            <section className="glass completed-list">
              <b>Completed files ({completedItems.length})</b>
              {completedItems.slice(0, 100).map((item, idx) => (
                <div className="completed-row" key={`${item.abs_path}-${idx}`}>
                  <div className="row-name">
                    <b>{item.name}</b>
                    <small className="mono">{item.rel_path}{item.deduped ? ' (deduplicated)' : ''}</small>
                  </div>
                  <button
                    className="reveal-btn"
                    title="Reveal File in Explorer"
                    aria-label={`Reveal ${item.name} in Explorer`}
                    onClick={() => handleRevealFile(item.abs_path)}
                  >
                    📂
                  </button>
                </div>
              ))}
              {completedItems.length > 100 && (
                <small>Showing first 100 of {completedItems.length} completed items.</small>
              )}
            </section>
          )}
        </main>
      )}

      {tab === 'History' && (
        <main className="narrow">
          <h1>Activity.</h1>
          {history.length ? history.map((h) => (
            <section key={h.session_id} className="glass">
              <b>{h.dry_run ? 'Dry-run' : h.transfer_mode.toUpperCase()} · {h.status}</b>
              <small>{h.device_id} · {h.files_copied} copied ({formatBytes(h.bytes_transferred)}) · {h.files_deduped} dedup · {h.files_deleted} deleted</small>
              <small>{new Date(h.started_at * 1000).toLocaleString()}</small>
            </section>
          )) : <section className="glass">No sync sessions recorded yet.</section>}
        </main>
      )}

      {tab === 'Settings' && (
        <main className="narrow">
          <h1>Make it yours.</h1>
          <section className="glass">
            <div className="line">
              <div><b>Launch silently on Windows boot</b><small>Runs watcher in the System Tray with no window</small></div>
              {renderToggle('Launch silently on Windows boot', autostart, handleToggleAutostart)}
            </div>
          </section>
          <section className="glass">
            <label>Glass tint: {opacity}%<input type="range" min="20" max="90" value={opacity} onChange={(e) => setOpacity(+e.target.value)} /></label>
            <div className="line"><span>Opaque fallback</span>{renderToggle('Opaque fallback', solid, setSolid)}</div>
          </section>
          <section className="glass">
            <b>Local state database</b>
            <small>{stateDbPath || '%LOCALAPPDATA%\\usb-sync\\state.db'}</small>
          </section>
        </main>
      )}

      {/* Floating Action Bar when 1+ files are selected, transferring, or just finished */}
      {(selectedSummary.count > 0 || running || (progress.phase === 'complete' && completedItems.length > 0)) && tab === 'Browse' && (
        <div className="floating-bar glass">
          <div className="fb-top">
            <b>
              {running
                ? `${progress.files_done}/${progress.total_files} · ${progress.speed_mb_s.toFixed(1)} MB/s`
                : selectedSummary.count > 0
                  ? `${selectedSummary.count} selected · ${formatBytes(selectedSummary.bytes)}`
                  : `Done · ${completedItems.length} file(s) ready`}
            </b>
            <div className="fb-controls">
              {selectedSummary.count > 0 && !running && (
                <>
                  <div className="mini-seg">
                    <button className={mode === 'copy' ? 'active' : ''} onClick={() => { setMode('copy'); setConfirmCut(false); }}>Copy</button>
                    <button
                      className={mode === 'cut' ? 'active' : ''}
                      disabled={isIphone}
                      title={isIphone ? 'Cut mode is not supported on iPhone PTP' : undefined}
                      onClick={() => {
                        if (isIphone) return;
                        setMode('cut');
                        setConfirmCut(false);
                      }}
                    >
                      Cut
                    </button>
                  </div>
                  <input className="dest-mini" value={dest} onChange={(e) => changeDest(e.target.value)} title={dest} />
                  <button className="chip" onClick={handleBrowseDest} disabled={!isTauri}>Browse</button>
                  {mode === 'cut' && (
                    <label className="cut-confirm">
                      <input type="checkbox" checked={confirmCut} onChange={(e) => setConfirmCut(e.target.checked)} />
                      Confirm Cut
                    </label>
                  )}
                  <button
                    className="primary compact"
                    disabled={previewBusy || loadingFiles || (mode === 'cut' && !confirmCut)}
                    onClick={() => runSelectedTransfer([...selectedIds], mode, confirmCut)}
                  >
                    Transfer Selected
                  </button>
                </>
              )}
              {running && (
                <button className="chip" onClick={handleCancelSync}>Cancel</button>
              )}
              {!running && progress.phase === 'complete' && (
                <>
                  <button className="primary compact" onClick={handleOpenFolder} disabled={!isTauri || !syncResult?.session_id}>
                    Open Folder in Explorer
                  </button>
                  <button className="chip" onClick={() => setTab('Progress')}>
                    View Files
                  </button>
                </>
              )}
            </div>
          </div>
          {running && (
            <div className="fb-progress">
              <div className="track"><div style={{ width: `${progress.percent}%` }} /></div>
              <small className="mono">{progress.current_file}</small>
            </div>
          )}
          {!running && progress.phase === 'failed' && progress.message && (
            <small className="warn">{progress.message}</small>
          )}
        </div>
      )}

      {/* File Preview Modal */}
      {previewFile && (
        <div className="modal-backdrop" onClick={() => setPreviewFile(null)}>
          <div className={'modal glass ' + (previewFile.mime_kind === 'pdf' ? 'pdf-modal' : '')} onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <div>
                <b>{previewFile.name}</b>
                <small>{previewFile.category}{previewFile.app_name ? ` · ${previewFile.app_name}` : ''} · {formatDate(previewFile.date_taken)} · {formatBytes(previewFile.size_bytes)}</small>
              </div>
              <div className="modal-actions">
                {previewFile.mime_kind === 'pdf' && previewPath && isTauri && (
                  <button
                    className="chip"
                    onClick={() => openPath(previewPath).catch((err) => setPreviewError(`Could not open PDF externally: ${err}`))}
                  >
                    Open Externally
                  </button>
                )}
                <button
                  className="primary compact"
                  disabled={running}
                  onClick={() => {
                    const id = previewFile.id;
                    setPreviewFile(null);
                    runSelectedTransfer([id], 'copy', false);
                  }}
                >
                  Copy This File
                </button>
                <button className="chip" onClick={() => setPreviewFile(null)}>×</button>
              </div>
            </div>
            <div className="modal-body">
              {previewLoading && <p>Loading preview from phone…</p>}
              {previewError && <p className="warn">{previewError}</p>}
              {!previewLoading && !previewError && previewSrc && previewFile.mime_kind === 'image' && (
                <img src={previewSrc} alt={previewFile.name} className="modal-media" />
              )}
              {!previewLoading && !previewError && previewSrc && previewFile.mime_kind === 'video' && (
                <video src={previewSrc} controls className="modal-media" />
              )}
              {!previewLoading && !previewError && previewSrc && previewFile.mime_kind === 'pdf' && (
                <iframe src={previewSrc} title={previewFile.name} className="modal-pdf" />
              )}
              {!previewLoading && !previewError && !previewSrc && (
                <div className="empty-state">
                  <span className="thumb-icon big">{kindIcon(previewFile.mime_kind)}</span>
                  <small>{isTauri ? 'Preview unavailable for this file type.' : 'Connect desktop app for live USB preview.'}</small>
                </div>
              )}
            </div>
            <div className="modal-foot">
              <small className="mono">→ {previewFile.planned_dest_path || previewFile.rel_path}</small>
            </div>
          </div>
        </div>
      )}

      {hoverInfo && !previewFile && (
        <HoverPreviewPopover
          info={hoverInfo}
          data={hoverData}
          posterSrc={thumbCache[hoverInfo.file.id]?.fast}
          loading={hoverLoading}
          videoProgress={hoverVideoPct}
          onVideoProgress={setHoverVideoPct}
        />
      )}

      {popup && (
        <aside key={popup.id} className={'popup glass' + (leavingPopup === popup.id ? ' popup-leaving' : '')}>
          <button className="close" onClick={() => setPopup(null)} aria-label="Dismiss">×</button>
          <h2>Device connected.</h2>
          <p>{popup.device_name} · {popup.usb_mode_label}</p>
          <strong>{popup.scan_truncated ? `${popup.new_items}+` : popup.new_items} new items</strong>
          <button className="primary" disabled={running} onClick={() => { setSelectedDeviceId(popup.device_id); setPopup(null); setTab('Browse'); if (popup.device_id !== loadedDeviceIdRef.current) loadFiles(popup.device_id, 'popup-browse'); }}>
            Browse files →
          </button>
        </aside>
      )}
    </div>
  );
}

createRoot(document.getElementById('root')).render(<App />);
