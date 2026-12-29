<script lang="ts" setup>
/**
 * La vista de touchpad del KVM: una superficie táctil que mueve el puntero de la
 * PC pareada. Los gestos los reconoce `TouchpadGestures` (`@/tools/touchpad`) y
 * cada evento viaja por el comando `send_input` a la sesión viva. Si no hay sesión
 * con un escritorio, se avisa en vez de fallar en silencio.
 *
 * Lo que dibuja sale de `@vasakgroup/vue-libvasak` y de los tokens del esquema de
 * VasakOS (decisión 8). El teclado queda para un segundo corte.
 */
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { useI18n } from '@vasakgroup/tauri-plugin-i18n';
import { ActionButton, EmptyState, ThemeIcon } from '@vasakgroup/vue-libvasak';
import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import { type PointerInput, TouchpadGestures } from '@/tools/touchpad';

const { t } = useI18n();

/** `App.vue` deja esta vista montada con `v-show`; `shown` dice si está visible. */
const props = defineProps<{ shown?: boolean }>();

/**
 * Las sesiones vivas, por `device_id`, con lo que dijo el escritorio: `true` si
 * soporta KVM (`kvm_available` del evento `sync-status`, tal cual viaja, en
 * snake_case). Una sesión que se corta sale del mapa.
 */
const sessions = ref<Map<string, boolean>>(new Map());
/** Hay sesión con algún escritorio. */
const hasSession = computed(() => sessions.value.size > 0);
/** El touchpad se ofrece sólo con sesión **y** un escritorio que soporta KVM. */
const kvmAvailable = computed(() => [...sessions.value.values()].some(Boolean));

let disposed = false;
let unlistenStatus: UnlistenFn | null = null;

onMounted(async () => {
	try {
		const un = await listen<{ device_id: string; connected: boolean; kvm_available?: boolean }>(
			'sync-status',
			(e) => {
				const next = new Map(sessions.value);
				if (e.payload.connected) {
					next.set(e.payload.device_id, e.payload.kvm_available === true);
				} else {
					next.delete(e.payload.device_id);
				}
				sessions.value = next;
			}
		);
		if (disposed) un();
		else unlistenStatus = un;
	} catch (error) {
		console.error('No se pudo escuchar el estado de la sesión', error);
	}
});

/** `true` cuando el último envío falló por no haber sesión con el escritorio. */
const offline = ref(false);
/**
 * IDs de los dedos apoyados (no un contador): `active` no parpadea al levantar sólo
 * uno de dos, y soltar un dedo ya descartado (por ejemplo tras ocultar la vista) no
 * descuenta de más a los que siguen abajo. `ref` envuelve el `Set` en un proxy
 * reactivo: `add`/`delete`/`clear` disparan el `computed`.
 */
const activePointers = ref(new Set<number>());
const active = computed(() => activePointers.value.size > 0);

/** Los eventos emitidos en el mismo instante viajan juntos, en un solo comando. */
let batch: PointerInput[] = [];

/**
 * Manda los eventos del mismo instante en **un** `send_input`, para que el backend
 * los encole todos o ninguno: un clic (`press` + `release`) no se parte aunque la
 * cola esté llena, y no deja el botón apretado en la PC. «No hay conexión» sólo
 * se muestra ante `no_session`; `dropped` (cola llena) se ignora, porque el
 * próximo movimiento lo reemplaza.
 */
function send(input: PointerInput): void {
	batch.push(input);
	if (batch.length > 1) return;
	queueMicrotask(() => {
		const events = batch;
		batch = [];
		// Si la vista se ocultó entre que se agendó el envío y este flush, no se
		// manda: un flush tardío no debe mover el puntero de la PC ya fuera del
		// touchpad. Tampoco se manda si el touchpad dejó de estar disponible (llegó
		// `kvm_available:false` o se desconectó): el destino ya no es válido.
		if (props.shown === false || !kvmAvailable.value) return;
		invoke('send_input', { events }).then(
			() => {
				offline.value = false;
			},
			(error: unknown) => {
				if (error === 'no_session') offline.value = true;
			}
		);
	});
}

const gestures = new TouchpadGestures({ emit: send });

// `onUnmounted` no corre al cambiar de pestaña (la vista queda montada con
// `v-show`): al ocultarse se cancela el gesto en curso y se olvidan los
// contactos, para no arrastrar un dedo «apoyado» a la próxima apertura.
watch(
	() => props.shown,
	(shown) => {
		if (shown === false) {
			gestures.cancel();
			activePointers.value.clear();
		}
	}
);

watch(kvmAvailable, (available) => {
	// Si el touchpad deja de estar disponible con un dedo apoyado, se cancela el gesto.
	if (!available) {
		gestures.cancel();
		activePointers.value.clear();
	} else {
		// Al recuperar la disponibilidad se limpia el aviso obsoleto de «sin conexión»:
		// una sesión KVM fresca invalida el `no_session` del último envío (el fallback
		// de errores se mantiene: un envío que falle vuelve a marcar `offline`).
		offline.value = false;
	}
});

function onDown(e: PointerEvent): void {
	(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
	activePointers.value.add(e.pointerId);
	gestures.down(e.pointerId, e.clientX, e.clientY);
}
function onMove(e: PointerEvent): void {
	gestures.move(e.pointerId, e.clientX, e.clientY);
}
function onUp(e: PointerEvent): void {
	gestures.up(e.pointerId);
	activePointers.value.delete(e.pointerId);
}
function onCancel(e: PointerEvent): void {
	// `pointercancel` se despacha por dedo: se descarta sólo ese contacto, no todos.
	// Un dedo cancelado mientras otro sigue apoyado no apaga la superficie ni corta
	// el movimiento del que queda.
	gestures.cancelPointer(e.pointerId);
	activePointers.value.delete(e.pointerId);
}

/** Los botones físicos del touchpad: clic izquierdo y derecho por separado. */
function click(button: 'left' | 'right'): void {
	send({ event: 'pointer_button', button, pressed: true });
	send({ event: 'pointer_button', button, pressed: false });
}

onUnmounted(() => {
	disposed = true;
	unlistenStatus?.();
	gestures.cancel();
});
</script>

<template>
  <section class="flex min-h-0 flex-1 flex-col gap-3 p-4">
    <EmptyState
      v-if="!kvmAvailable"
      class="min-h-48 min-w-0 flex-1 rounded-corner-l border border-ui-line bg-ui-surface/70 p-4 shadow-surface-m"
      :title="hasSession ? t('touchpad.unavailableTitle') : t('touchpad.noSessionTitle')"
      :note="hasSession ? t('touchpad.unavailable') : t('touchpad.noConnection')"
      icon="input-touchpad"
      icon-type="symbol" />

    <output
      v-if="kvmAvailable && offline"
      class="rounded-corner-m bg-ui-surface/70 px-4 py-3 text-center text-sm text-tx-muted">
      {{ t('touchpad.noConnection') }}
    </output>

    <div
      v-if="kvmAvailable"
      role="application"
      :aria-label="t('touchpad.surface')"
      class="flex min-h-48 min-w-0 flex-1 touch-none select-none flex-col items-center justify-center gap-3 rounded-corner-l border border-ui-line p-4 shadow-surface-m transition-colors duration-150 ease-in-out"
      :class="active ? 'bg-ui-surface' : 'bg-ui-surface/70'"
      @pointerdown="onDown"
      @pointermove="onMove"
      @pointerup="onUp"
      @pointercancel="onCancel"
      @contextmenu.prevent>
      <ThemeIcon
        name="input-touchpad"
        type="symbol"
        :size="40"
        :fallbacks="['input-mouse', 'input-tablet']"
        tint
        class="text-tx-muted" />
      <p class="text-center text-sm text-tx-muted">{{ t('touchpad.help') }}</p>
    </div>

    <div v-if="kvmAvailable" class="grid min-w-0 grid-cols-2 gap-3">
      <ActionButton
        :label="t('touchpad.leftClick')"
        variant="secondary"
        size="lg"
        full-width
        @click="click('left')" />
      <ActionButton
        :label="t('touchpad.rightClick')"
        variant="secondary"
        size="lg"
        full-width
        @click="click('right')" />
    </div>
  </section>
</template>
