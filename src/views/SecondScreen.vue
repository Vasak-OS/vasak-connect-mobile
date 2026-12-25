<script lang="ts" setup>
/**
 * La segunda pantalla: el teléfono como monitor extendido del escritorio.
 *
 * La salida extendida existe sólo en la PC; el teléfono es un display tonto que
 * pinta los cuadros JPEG (MJPEG) que llegan por evento. Acá sólo se pide la
 * sesión con la geometría real del teléfono, se pinta cada cuadro en un `<img>` a
 * pantalla completa y se ofrece cortar. Todo el I/O y el decode van por Rust y
 * el WebView.
 *
 * Eventos del lado de Rust: `second-screen-state` (arranque y corte) y
 * `second-screen-frame` (un cuadro como `data:` URL).
 */
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { useI18n } from '@vasakgroup/tauri-plugin-i18n';
import { onMounted, onUnmounted, ref } from 'vue';

interface ScreenState {
	id: string;
	request_id: string | null;
	active: boolean;
	message: string | null;
}

interface ScreenFrame {
	id: string;
	data_url: string;
}

/** Refresco fijo por omisión (mHz); no se lee del WebView. */
const DEFAULT_REFRESH_MHZ = 60000;

/** Plazo (ms) para que el escritorio confirme el arranque antes de rendirse. */
const START_TIMEOUT_MS = 10000;

const { t } = useI18n();

/** El id de la segunda pantalla activa (`null` si no hay). */
const activeId = ref<string | null>(null);
const frameUrl = ref<string | null>(null);
const starting = ref(false);
const error = ref<string | null>(null);
/** Aviso suave (no es un error) cuando el escritorio no contesta. */
const notice = ref<string | null>(null);
/** Las dos suscripciones de evento están activas; sin ellas no se puede arrancar. */
const subscriptionsReady = ref(false);
/** Falló la suscripción a los eventos (con motivo); se ofrece reintentar. */
const setupError = ref<string | null>(null);
const settingUp = ref(false);

let disposed = false;
const unlistens: UnlistenFn[] = [];
let startTimer: ReturnType<typeof setTimeout> | null = null;
/** El pedido de arranque vigente; una oferta de otro pedido se ignora. */
let currentRequestId: string | null = null;

function clearStartTimer(): void {
	if (startTimer !== null) {
		clearTimeout(startTimer);
		startTimer = null;
	}
}

async function subscribe<T>(eventName: string, handle: (payload: T) => void): Promise<void> {
	const unlisten = await listen<T>(eventName, (e) => handle(e.payload));
	if (disposed) {
		unlisten();
	} else {
		unlistens.push(unlisten);
	}
}

/** Corta en el escritorio un pedido o un flujo por su id; idempotente. */
async function stopById(id: string): Promise<void> {
	try {
		await invoke('second_screen_stop', { id });
	} catch (e) {
		console.error('No se pudo cortar la segunda pantalla', e);
	}
}

/** Vence el pedido vigente: lo cancela en el escritorio para frenar una oferta tardía. */
function expireStart(requestId: string): void {
	startTimer = null;
	if (currentRequestId !== requestId) {
		return;
	}
	currentRequestId = null;
	starting.value = false;
	notice.value = t('segundaPantalla.sinRespuesta');
	void stopById(requestId);
}

/** Pide la segunda pantalla con el tamaño real (px físicos) y la densidad del teléfono. */
async function start(): Promise<void> {
	error.value = null;
	notice.value = null;
	starting.value = true;
	const density = window.devicePixelRatio || 1;
	const requestId = crypto.randomUUID();
	currentRequestId = requestId;
	// El plazo corre desde antes del invoke: una cola llena no lo posterga.
	clearStartTimer();
	startTimer = setTimeout(() => expireStart(requestId), START_TIMEOUT_MS);
	try {
		await invoke('second_screen_start', {
			requestId,
			width: Math.round(window.screen.width * density),
			height: Math.round(window.screen.height * density),
			refreshMhz: DEFAULT_REFRESH_MHZ,
			density: Math.round(density * 160),
		});
	} catch (e) {
		// Un fallo tardío de un intento ya vencido o reemplazado no toca el estado.
		if (currentRequestId === requestId) {
			currentRequestId = null;
			clearStartTimer();
			starting.value = false;
			error.value = String(e);
		}
	}
}

async function stop(): Promise<void> {
	const id = activeId.value;
	if (id === null) {
		return;
	}
	await stopById(id);
}

function handleState(s: ScreenState): void {
	if (s.active) {
		// Una oferta que no es del pedido vigente (vencido o ajeno) no abre la pantalla.
		if (s.request_id === null || s.request_id !== currentRequestId) {
			return;
		}
		starting.value = false;
		clearStartTimer();
		notice.value = null;
		if (activeId.value !== s.id) {
			frameUrl.value = null;
		}
		activeId.value = s.id;
		error.value = null;
		return;
	}
	if (s.id === currentRequestId || s.request_id === currentRequestId) {
		// El pedido vigente murió antes de arrancar (o su flujo cortó).
		if (currentRequestId !== null) {
			currentRequestId = null;
			starting.value = false;
			clearStartTimer();
			notice.value = null;
			if (activeId.value === null || activeId.value === s.id) {
				activeId.value = null;
				frameUrl.value = null;
				error.value = s.message;
			}
			return;
		}
	}
	if (activeId.value === s.id) {
		activeId.value = null;
		frameUrl.value = null;
		error.value = s.message;
	}
}

/** Suscribe los dos eventos; el arranque queda habilitado sólo si ambas quedan activas. */
async function setupSubscriptions(): Promise<void> {
	if (settingUp.value || subscriptionsReady.value) {
		return;
	}
	settingUp.value = true;
	setupError.value = null;
	try {
		await subscribe<ScreenState>('second-screen-state', handleState);
		await subscribe<ScreenFrame>('second-screen-frame', (f) => {
			if (f.id === activeId.value) {
				frameUrl.value = f.data_url;
			}
		});
		subscriptionsReady.value = !disposed;
	} catch (e) {
		console.error('No se pudo escuchar la segunda pantalla', e);
		for (const unlisten of unlistens.splice(0)) {
			unlisten();
		}
		subscriptionsReady.value = false;
		setupError.value = String(e);
	} finally {
		settingUp.value = false;
	}
}

onMounted(setupSubscriptions);

onUnmounted(() => {
	disposed = true;
	clearStartTimer();
	for (const unlisten of unlistens) {
		unlisten();
	}
	if (currentRequestId !== null) {
		void stopById(currentRequestId);
		currentRequestId = null;
	}
	if (activeId.value !== null) {
		void stop();
	}
});
</script>

<template>
  <section class="flex w-full max-w-sm flex-col gap-3">
    <h2 class="px-1 text-sm font-medium text-tx-muted">
      {{ t('segundaPantalla.titulo') }}
    </h2>
    <div class="flex flex-col gap-3 rounded-corner-m bg-ui-surface/70 p-4 shadow-surface-s">
      <p class="text-sm text-tx-muted">{{ t('segundaPantalla.descripcion') }}</p>
      <p v-if="error !== null" class="text-sm text-status-error">
        {{ t('segundaPantalla.error') }} {{ error }}
      </p>
      <p v-if="notice !== null" class="text-sm text-tx-muted">{{ notice }}</p>
      <div v-if="setupError !== null" class="flex flex-col gap-2">
        <p class="text-sm text-status-error">
          {{ t('segundaPantalla.errorSetup') }} {{ setupError }}
        </p>
        <button
          type="button"
          class="min-h-11 rounded-corner-m bg-ui-surface px-4 py-2 text-sm font-medium text-tx-main shadow-surface-s transition-opacity hover:opacity-90 disabled:opacity-50"
          :disabled="settingUp"
          @click="setupSubscriptions">
          {{ t('segundaPantalla.reintentar') }}
        </button>
      </div>
      <button
        type="button"
        class="min-h-11 rounded-corner-m bg-primary px-4 py-2 text-sm font-medium text-tx-on-primary transition-opacity hover:opacity-90 disabled:opacity-50"
        :disabled="!subscriptionsReady || starting || activeId !== null"
        @click="start">
        {{ starting ? t('segundaPantalla.iniciando') : t('segundaPantalla.activar') }}
      </button>
    </div>

    <!-- La superficie extendida: a pantalla completa y sin cromo, salvo el botón de cortar. -->
    <div v-if="activeId !== null" class="fixed inset-0 z-20 bg-ui-bg">
      <img
        v-if="frameUrl !== null"
        :src="frameUrl"
        alt=""
        class="h-full w-full object-contain select-none"
        draggable="false" />
      <button
        type="button"
        class="absolute right-3 top-3 min-h-11 rounded-corner-m bg-ui-shell px-4 py-2 text-sm font-medium text-tx-main shadow-surface-s"
        @click="stop">
        {{ t('segundaPantalla.cortar') }}
      </button>
    </div>
  </section>
</template>
