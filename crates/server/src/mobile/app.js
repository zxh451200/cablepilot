(() => {
  'use strict';
  const $ = id => document.getElementById(id);
  const tokenKey = 'cablepilot.mobile.session';
  let token = localStorage.getItem(tokenKey) || '';
  let sku = null;
  let idempotencyKey = '';
  let receiptId = '';
  let scanTarget = 'product';
  let detecting = false;
  let detector = null;
  let stream = null;
  let frame = 0;

  async function api(path, options = {}) {
    const headers = { 'Content-Type': 'application/json', ...(options.headers || {}) };
    if (token) headers.Authorization = `Bearer ${token}`;
    const response = await fetch(`/api/v1${path}`, { ...options, headers, cache: 'no-store' });
    if (response.status === 401 && path !== '/mobile/pairings/redeem') {
      logout(false);
      throw new Error('登录已失效，请重新绑定手机');
    }
    const body = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(body.error?.message || body.message || `请求失败（${response.status}）`);
    return body;
  }

  function status(id, message, kind = '') {
    const node = $(id);
    node.textContent = message;
    node.className = `status ${kind}`.trim();
    node.hidden = !message;
  }

  function newKey() {
    return crypto.randomUUID ? crypto.randomUUID() : `${Date.now()}-${Math.random().toString(16).slice(2)}`;
  }

  async function start() {
    const pair = new URLSearchParams(location.search).get('pair');
    if (pair) {
      $('pair-code').value = pair.toUpperCase();
      history.replaceState(null, '', '/mobile');
    }
    const ua = navigator.userAgent;
    $('device-name').value = /iPhone|iPad/.test(ua) ? '我的 iPhone' : /Android/.test(ua) ? '我的安卓手机' : '我的手机';
    if (!token) return;
    try {
      const me = await api('/auth/me');
      if (!me.permissions.includes('inventory.receive')) throw new Error('当前账号没有入库权限');
      $('account').textContent = `${me.display_name} · 入库权限已启用`;
      $('pair-panel').hidden = true;
      $('receive-panel').hidden = false;
      $('devices-button').hidden = false;
      $('submit-bar').hidden = false;
      $('submit-button').disabled = false;
      const warehouses = await api('/warehouses');
      $('warehouse').replaceChildren(...warehouses.map(item => {
        const option = document.createElement('option');
        option.value = item.id;
        option.textContent = `${item.code} · ${item.name}`;
        return option;
      }));
      idempotencyKey = localStorage.getItem('cablepilot.mobile.pending-key') || newKey();
      receiptId = localStorage.getItem('cablepilot.mobile.pending-receipt') || newKey();
      localStorage.setItem('cablepilot.mobile.pending-key', idempotencyKey);
      localStorage.setItem('cablepilot.mobile.pending-receipt', receiptId);
    } catch (error) {
      logout(false);
      status('pair-status', error.message, 'error');
    }
  }

  async function pair() {
    const code = $('pair-code').value.trim().toUpperCase();
    if (code.length !== 10) return status('pair-status', '请输入 10 位配对码', 'error');
    $('pair-button').disabled = true;
    status('pair-status', '正在绑定…');
    try {
      const session = await api('/mobile/pairings/redeem', {
        method: 'POST', body: JSON.stringify({ code, device_name: $('device-name').value })
      });
      token = session.token;
      localStorage.setItem(tokenKey, token);
      localStorage.setItem('cablepilot.mobile.session-id', session.session_id);
      localStorage.removeItem('cablepilot.mobile.pending-key');
      localStorage.removeItem('cablepilot.mobile.pending-receipt');
      status('pair-status', '绑定成功');
      await start();
    } catch (error) {
      status('pair-status', error.message, 'error');
    } finally {
      $('pair-button').disabled = false;
    }
  }

  function logout(revoke = true) {
    if (revoke && token) api('/auth/logout', { method: 'POST' }).catch(() => {});
    localStorage.removeItem(tokenKey);
    localStorage.removeItem('cablepilot.mobile.session-id');
    localStorage.removeItem('cablepilot.mobile.pending-key');
    localStorage.removeItem('cablepilot.mobile.pending-receipt');
    token = '';
    $('account').textContent = '先绑定这台手机，再开始扫码';
    $('pair-panel').hidden = false;
    $('receive-panel').hidden = true;
    $('devices-panel').hidden = true;
    $('devices-button').hidden = true;
    $('submit-bar').hidden = true;
    $('submit-button').disabled = true;
  }

  async function resolveProduct() {
    const barcode = $('product-code').value.trim();
    if (!barcode) return status('receive-status', '请先扫描或输入商品条码', 'error');
    try {
      const match = await api(`/mobile/resolve?barcode=${encodeURIComponent(barcode)}`);
      if (!match) throw new Error('没有找到对应商品，请确认条码已登记');
      sku = match.sku;
      $('product-name').textContent = sku.name;
      $('product-meta').textContent = `${sku.code} · ${match.matched_by === 'internal_code' ? '内部编码' : '厂家条码'}`;
      $('product-result').hidden = false;
      $('scan-product').hidden = true;
      $('receive-form').classList.remove('flash');
      void $('receive-form').offsetWidth;
      $('receive-form').classList.add('flash');
      status('receive-status', '');
    } catch (error) {
      status('receive-status', error.message, 'error');
    }
  }

  async function openCamera(target) {
    if (!navigator.mediaDevices?.getUserMedia) {
      scanTarget = target;
      status('receive-status', '此浏览器不能打开相机，请手动输入条码', 'error');
      $(target === 'product' ? 'product-code' : 'reel-code').focus();
      return;
    }
    scanTarget = target;
    $('scan-title').textContent = target === 'product' ? '扫描商品条码' : '扫描盘号';
    try {
      stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: { ideal: 'environment' } }, audio: false });
      $('camera').srcObject = stream;
      await $('camera').play();
      $('scanner').hidden = false;
      if ('BarcodeDetector' in window) {
        const formats = target === 'product'
          ? ['ean_13', 'ean_8', 'upc_a', 'upc_e', 'code_128', 'code_39', 'code_93', 'itf', 'qr_code']
          : ['code_128', 'code_39', 'code_93', 'itf', 'qr_code'];
        detector = new BarcodeDetector({ formats: await BarcodeDetector.getSupportedFormats().then(all => all.filter(value => formats.includes(value))) });
        detect();
      } else {
        $('camera-hint').textContent = '此浏览器不支持自动识别，请取消后手动输入';
      }
    } catch (error) {
      closeCamera();
      status('receive-status', '无法使用相机，请检查相机权限或手动输入', 'error');
    }
  }

  async function detect() {
    if (!detector || $('scanner').hidden || detecting) return;
    detecting = true;
    try {
      const codes = await detector.detect($('camera'));
      if (codes.length) {
        const value = codes[0].rawValue.trim();
        closeCamera();
        if (scanTarget === 'product') {
          $('product-code').value = value;
          await resolveProduct();
        } else {
          $('reel-code').value = value;
          $('reel-code').focus();
        }
        return;
      }
    } catch (_) {
      // 识别瞬时失败时继续下一帧。
    }
    detecting = false;
    frame = requestAnimationFrame(detect);
  }

  function closeCamera() {
    cancelAnimationFrame(frame);
    detector = null;
    detecting = false;
    if (stream) stream.getTracks().forEach(track => track.stop());
    stream = null;
    $('camera').srcObject = null;
    $('scanner').hidden = true;
  }

  async function submit(event) {
    event.preventDefault();
    if (!sku) return status('receive-status', '请先识别商品', 'error');
    const length = $('length').value.trim();
    const cost = $('cost').value.trim();
    if (!(Number(length) > 0) || Number.isNaN(Number(length))) return status('receive-status', '长度必须大于 0', 'error');
    if (Number(cost) < 0 || Number.isNaN(Number(cost))) return status('receive-status', '成本不能小于 0', 'error');
    $('submit-button').disabled = true;
    status('receive-status', '正在入库…');
    try {
      const result = await api('/reels/receive', {
        method: 'POST',
        headers: { 'Idempotency-Key': idempotencyKey },
        body: JSON.stringify({
          warehouse_id: $('warehouse').value, sku_id: sku.id,
          reel_code: $('reel-code').value.trim(), lot_code: $('lot-code').value.trim() || null,
          length_m: length, cost_value: cost, quality_status: $('quality').value,
          receipt_id: receiptId
        })
      });
      localStorage.removeItem('cablepilot.mobile.pending-key');
      idempotencyKey = newKey();
      receiptId = newKey();
      localStorage.setItem('cablepilot.mobile.pending-key', idempotencyKey);
      localStorage.setItem('cablepilot.mobile.pending-receipt', receiptId);
      status('receive-status', `入库成功：${result.reel_code || $('reel-code').value}`, 'success');
      $('receive-form').reset();
      clearProduct();
      $('product-code').focus();
    } catch (error) {
      status('receive-status', `${error.message}。请保留当前内容后重试。`, 'error');
    } finally {
      $('submit-button').disabled = false;
    }
  }

  function clearProduct() {
    sku = null;
    $('product-code').value = '';
    $('product-result').hidden = true;
    $('scan-product').hidden = false;
  }

  async function showDevices() {
    $('devices-panel').hidden = !$('devices-panel').hidden;
    if ($('devices-panel').hidden) return;
    try {
      const devices = await api('/mobile/devices');
      $('device-list').replaceChildren();
      if (!devices.length) {
        const empty = document.createElement('p');
        empty.className = 'hint';
        empty.textContent = '还没有已绑定的手机。';
        $('device-list').append(empty);
      }
      devices.forEach(device => {
        const row = document.createElement('div');
        row.className = 'device';
        const name = document.createElement('div');
        const strong = document.createElement('strong');
        strong.textContent = device.device_name || '手机设备';
        const small = document.createElement('small');
        small.textContent = `有效期至 ${new Date(device.expires_at).toLocaleDateString()}`;
        name.append(strong, document.createElement('br'), small);
        const remove = document.createElement('button');
        remove.type = 'button';
        remove.textContent = '移除';
        remove.onclick = async () => {
          if (!confirm(`移除“${device.device_name || '手机设备'}”？`)) return;
          try {
            await api(`/mobile/devices/${device.id}`, { method: 'DELETE' });
            if (localStorage.getItem('cablepilot.mobile.session-id') === device.id) {
              logout(false);
              return;
            }
            await showDevices();
          } catch (error) { alert(error.message); }
        };
        row.append(name, remove);
        $('device-list').append(row);
      });
    } catch (error) { alert(error.message); }
  }

  $('pair-button').onclick = pair;
  $('pair-code').oninput = () => { $('pair-code').value = $('pair-code').value.toUpperCase().replace(/[^A-Z0-9]/g, ''); };
  $('scan-product').onclick = () => openCamera('product');
  $('scan-reel').onclick = () => openCamera('reel');
  $('product-code').onchange = resolveProduct;
  $('product-code').onkeydown = event => { if (event.key === 'Enter') { event.preventDefault(); resolveProduct(); } };
  $('clear-product').onclick = clearProduct;
  $('close-camera').onclick = closeCamera;
  $('devices-button').onclick = showDevices;
  $('receive-form').onsubmit = submit;
  if ('serviceWorker' in navigator) navigator.serviceWorker.register('/mobile/sw.js').catch(() => {});
  start();
})();
