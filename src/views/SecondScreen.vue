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

let disposed = false;
const unlistens: UnlistenFn[] = [];
let startTimer: ReturnType<typeof setTimeout> | null = null;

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

/** Pide la segunda pantalla con el tamaño real (px físicos) y la densidad del teléfono. */
async function start(): Promise<void> {
	error.value = null;
	notice.value = null;
	starting.value = true;
	const density = window.devicePixelRatio || 1;
	try {
		await invoke('second_screen_start', {
			width: Math.round(window.screen.width * density),
			height: Math.round(window.screen.height * density),
			refreshMhz: DEFAULT_REFRESH_MHZ,
			density: Math.round(density * 160),
		});
		clearStartTimer();
		startTimer = setTimeout(() => {
			startTimer = null;
			if (starting.value) {
				starting.value = false;
				notice.value = t('segundaPantalla.sinRespuesta');
			}
		}, START_TIMEOUT_MS);
	} catch (e) {
		clearStartTimer();
		starting.value = false;
		error.value = String(e);
	}
}

async function stop(): Promise<void> {
	const id = activeId.value;
	if (id === null) {
		return;
	}
	try {
		await invoke('second_screen_stop', { id });
	} catch (e) {
		console.error('No se pudo cortar la segunda pantalla', e);
	}
}

onMounted(async () => {
	try {
		await subscribe<ScreenState>('second-screen-state', (s) => {
			starting.value = false;
			clearStartTimer();
			notice.value = null;
			if (s.active) {
				activeId.value = s.id;
				error.value = null;
			} else if (activeId.value === null || activeId.value === s.id) {
				activeId.value = null;
				frameUrl.value = null;
				error.value = s.message;
			}
		});
		await subscribe<ScreenFrame>('second-screen-frame', (f) => {
			if (f.id === activeId.value) {
				frameUrl.value = f.data_url;
			}
		});
	} catch (e) {
		console.error('No se pudo escuchar la segunda pantalla', e);
		for (const unlisten of unlistens.splice(0)) {
			unlisten();
		}
	}
});

onUnmounted(() => {
	disposed = true;
	clearStartTimer();
	for (const unlisten of unlistens) {
		unlisten();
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
      <button
        type="button"
        class="min-h-11 rounded-corner-m bg-primary px-4 py-2 text-sm font-medium text-tx-on-primary transition-opacity hover:opacity-90 disabled:opacity-50"
        :disabled="starting || activeId !== null"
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
