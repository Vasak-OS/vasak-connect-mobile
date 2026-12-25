/**
 * La segunda pantalla del teléfono: qué ofertas abren el display y qué no.
 *
 * Monta de verdad `SecondScreen.vue` con los eventos de Tauri a mano: la prueba
 * captura los manejadores de `second-screen-state` y `second-screen-frame` y los
 * dispara como lo haría el backend de Rust, y registra cada `invoke`.
 *
 * Qué tiene que cumplirse:
 * - una oferta `active` de un pedido que no es el vigente (vencido o ajeno) NO
 *   abre el display;
 * - al vencer el plazo de arranque se cancela el pedido en el escritorio
 *   (`second_screen_stop` con el `request_id`), así la oferta tardía se corta;
 * - al cambiar el id del flujo se borra el último cuadro, para no pintar un
 *   cuadro del flujo anterior.
 */

import { afterEach, beforeEach, describe, expect, mock, test } from 'bun:test';
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils';

type Manejador = (e: { payload: unknown }) => void;

const manejadores = new Map<string, Manejador>();
const invocaciones: Array<{ comando: string; args: Record<string, unknown> | undefined }> = [];
const temporizadores: Array<{ callback: () => void; ms: number }> = [];

const core = await import('@tauri-apps/api/core');
const eventos = await import('@tauri-apps/api/event');

mock.module('@tauri-apps/api/core', () => ({
	...core,
	invoke: async (comando: string, args?: Record<string, unknown>) => {
		invocaciones.push({ comando, args });
		return undefined;
	},
}));
mock.module('@tauri-apps/api/event', () => ({
	...eventos,
	listen: async (nombre: string, manejador: Manejador) => {
		manejadores.set(nombre, manejador);
		return () => {};
	},
}));

const { default: SecondScreen } = await import('../src/views/SecondScreen.vue');

const setTimeoutOriginal = globalThis.setTimeout;
const clearTimeoutOriginal = globalThis.clearTimeout;
let wrapper: VueWrapper | null = null;

beforeEach(() => {
	manejadores.clear();
	invocaciones.length = 0;
	temporizadores.length = 0;
	// Sólo se captura el plazo de arranque (10 s); el resto del reloj sigue real.
	globalThis.setTimeout = ((callback: () => void, ms?: number, ...resto: unknown[]) => {
		if (ms === 10000) {
			temporizadores.push({ callback, ms });
			return temporizadores.length as unknown as ReturnType<typeof setTimeout>;
		}
		return setTimeoutOriginal(callback, ms, ...resto);
	}) as typeof setTimeout;
	globalThis.clearTimeout = ((id?: ReturnType<typeof setTimeout>) => {
		if (typeof id === 'number' && id >= 1 && id <= temporizadores.length) {
			temporizadores[id - 1] = { callback: () => {}, ms: 10000 };
			return;
		}
		clearTimeoutOriginal(id);
	}) as typeof clearTimeout;
});

afterEach(() => {
	wrapper?.unmount();
	wrapper = null;
	globalThis.setTimeout = setTimeoutOriginal;
	globalThis.clearTimeout = clearTimeoutOriginal;
});

async function montarYPedir(): Promise<string> {
	wrapper = mount(SecondScreen);
	await flushPromises();
	await wrapper.find('button.bg-primary').trigger('click');
	await flushPromises();
	const pedido = invocaciones.find((i) => i.comando === 'second_screen_start');
	expect(pedido).toBeDefined();
	return String(pedido?.args?.requestId);
}

function emitir(evento: string, payload: unknown) {
	const manejador = manejadores.get(evento);
	expect(manejador).toBeDefined();
	manejador?.({ payload });
}

const abierto = () => wrapper?.find('.fixed.inset-0').exists() ?? false;

describe('la segunda pantalla del teléfono', () => {
	test('una oferta activa de un pedido que no es el vigente no abre el display', async () => {
		await montarYPedir();

		emitir('second-screen-state', {
			id: 'flujo-ajeno',
			request_id: 'otro-pedido',
			active: true,
			message: null,
		});
		await flushPromises();

		expect(abierto()).toBe(false);
	});

	test('una oferta activa sin request_id no abre el display', async () => {
		await montarYPedir();

		emitir('second-screen-state', { id: 'flujo', request_id: null, active: true, message: null });
		await flushPromises();

		expect(abierto()).toBe(false);
	});

	test('una oferta activa del pedido vigente abre el display', async () => {
		const requestId = await montarYPedir();

		emitir('second-screen-state', {
			id: 'flujo-1',
			request_id: requestId,
			active: true,
			message: null,
		});
		await flushPromises();

		expect(abierto()).toBe(true);
	});

	test('al vencer el plazo se cancela el pedido en el escritorio con su request_id', async () => {
		const requestId = await montarYPedir();
		expect(temporizadores).toHaveLength(1);

		temporizadores[0]?.callback();
		await flushPromises();

		const corte = invocaciones.find((i) => i.comando === 'second_screen_stop');
		expect(corte?.args).toEqual({ id: requestId });
	});

	test('la oferta tardía de un pedido vencido no abre el display', async () => {
		const requestId = await montarYPedir();
		temporizadores[0]?.callback();
		await flushPromises();

		emitir('second-screen-state', {
			id: 'flujo-tardio',
			request_id: requestId,
			active: true,
			message: null,
		});
		await flushPromises();

		expect(abierto()).toBe(false);
	});

	test('al cambiar el id del flujo se borra el último cuadro', async () => {
		const requestId = await montarYPedir();
		emitir('second-screen-state', {
			id: 'flujo-1',
			request_id: requestId,
			active: true,
			message: null,
		});
		emitir('second-screen-frame', { id: 'flujo-1', data_url: 'data:image/jpeg;base64,AAAA' });
		await flushPromises();
		expect(wrapper?.find('img').exists()).toBe(true);

		emitir('second-screen-state', {
			id: 'flujo-2',
			request_id: requestId,
			active: true,
			message: null,
		});
		await flushPromises();

		expect(abierto()).toBe(true);
		expect(wrapper?.find('img').exists()).toBe(false);
	});

	test('un cuadro de otro flujo no se pinta', async () => {
		const requestId = await montarYPedir();
		emitir('second-screen-state', {
			id: 'flujo-1',
			request_id: requestId,
			active: true,
			message: null,
		});
		emitir('second-screen-frame', { id: 'otro', data_url: 'data:image/jpeg;base64,AAAA' });
		await flushPromises();

		expect(wrapper?.find('img').exists()).toBe(false);
	});
});
