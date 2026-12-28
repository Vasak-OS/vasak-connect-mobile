/**
 * La vista del touchpad cuando deja de estar visible.
 *
 * `App.vue` mantiene las dos vistas montadas con `v-show`, así que `onUnmounted`
 * no corre al cambiar de pestaña. La vista recibe `shown` y, cuando pasa a
 * oculta, no debe dejar escapar movimiento del puntero:
 * - un envío agendado justo antes de ocultarse no se manda cuando el flush llega
 *   con la vista ya oculta;
 * - un dedo que quedó apoyado se olvida, para no arrancar en modo scroll la
 *   próxima vez que se abra el touchpad.
 */

import { beforeEach, describe, expect, mock, test } from 'bun:test';
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils';

const invocaciones: Array<{ comando: string; args: Record<string, unknown> | undefined }> = [];
/** Error con el que rechaza `send_input`; `null` deja que el envío salga bien. */
let falloDeEnvio: string | null = null;

const core = await import('@tauri-apps/api/core');
mock.module('@tauri-apps/api/core', () => ({
	...core,
	invoke: async (comando: string, args?: Record<string, unknown>) => {
		invocaciones.push({ comando, args });
		if (comando === 'send_input' && falloDeEnvio !== null) throw falloDeEnvio;
		return undefined;
	},
}));

// El touchpad sólo se ofrece con sesión y KVM: el doble de `listen` guarda el
// oyente de `sync-status` para que cada prueba pueda emitir el estado.
const eventos = await import('@tauri-apps/api/event');
const oyentes: Array<(e: { payload: unknown }) => void> = [];
mock.module('@tauri-apps/api/event', () => ({
	...eventos,
	listen: async (_nombre: string, manejador: (e: { payload: unknown }) => void) => {
		oyentes.push(manejador);
		return () => {};
	},
}));

const { default: TouchpadView } = await import('../src/views/TouchpadView.vue');

beforeEach(() => {
	invocaciones.length = 0;
	oyentes.length = 0;
	falloDeEnvio = null;
});

async function montar(shown: boolean): Promise<VueWrapper> {
	const wrapper = mount(TouchpadView, { props: { shown } });
	// Sesión viva con un escritorio que soporta KVM.
	await flushPromises();
	for (const o of oyentes) o({ payload: { device_id: 'pc', connected: true, kvm_available: true } });
	await flushPromises();
	return wrapper;
}

const enviosDeEntrada = () => invocaciones.filter((i) => i.comando === 'send_input');

describe('la vista del touchpad al ocultarse', () => {
	test('con la vista visible, un clic manda la entrada al escritorio', async () => {
		const wrapper = await montar(true);
		await wrapper.findAll('button')[0].trigger('click');
		await flushPromises();
		expect(enviosDeEntrada()).toHaveLength(1);
		// Un solo envío con el par completo, para que el backend nunca parta press/release.
		expect(enviosDeEntrada()[0].args?.events).toEqual([
			{ event: 'pointer_button', button: 'left', pressed: true },
			{ event: 'pointer_button', button: 'left', pressed: false },
		]);
		wrapper.unmount();
	});

	test('con la vista oculta, un flush que llega tarde no manda la entrada', async () => {
		const wrapper = await montar(false);
		await wrapper.findAll('button')[0].trigger('click');
		await flushPromises();
		expect(enviosDeEntrada()).toHaveLength(0);
		wrapper.unmount();
	});

	test('al ocultarse se olvida el dedo que quedó apoyado', async () => {
		const wrapper = await montar(true);
		const superficie = wrapper.find('[role="application"]');
		await superficie.trigger('pointerdown', { pointerId: 1 });
		expect(superficie.classes()).toContain('bg-ui-surface');

		await wrapper.setProps({ shown: false });
		expect(superficie.classes()).toContain('bg-ui-surface/70');
		wrapper.unmount();
	});
	test('soltar un dedo descartado al ocultar no apaga la superficie si otro sigue apoyado', async () => {
		const wrapper = await montar(true);
		const superficie = wrapper.find('[role="application"]');
		await superficie.trigger('pointerdown', { pointerId: 1 });
		await wrapper.setProps({ shown: false });
		await wrapper.setProps({ shown: true });
		await superficie.trigger('pointerdown', { pointerId: 2 });
		await superficie.trigger('pointerup', { pointerId: 1 });

		// El dedo 2 sigue abajo: la superficie tiene que seguir activa.
		expect(superficie.classes()).toContain('bg-ui-surface');
		expect(superficie.classes()).not.toContain('bg-ui-surface/70');

		await superficie.trigger('pointerup', { pointerId: 2 });
		expect(superficie.classes()).toContain('bg-ui-surface/70');
		wrapper.unmount();
	});

	test('ocultar cancela el gesto en curso: el dedo nuevo mueve el puntero y no hace scroll', async () => {
		const wrapper = await montar(true);
		const superficie = wrapper.find('[role="application"]');
		// Un dedo queda apoyado en medio de un gesto cuando se oculta la vista.
		await superficie.trigger('pointerdown', { pointerId: 1, clientX: 10, clientY: 10 });
		await wrapper.setProps({ shown: false });
		await wrapper.setProps({ shown: true });
		invocaciones.length = 0;

		// Al reabrir, un dedo nuevo se apoya y se mueve: si el reconocedor no se
		// reinició, todavía cuenta el dedo viejo y esto sería un scroll de dos dedos.
		await superficie.trigger('pointerdown', { pointerId: 2, clientX: 100, clientY: 100 });
		await superficie.trigger('pointermove', { pointerId: 2, clientX: 100, clientY: 200 });
		await superficie.trigger('pointerup', { pointerId: 2 });
		await flushPromises();

		const eventos = enviosDeEntrada().flatMap((i) => i.args?.events as Array<{ event: string }>);
		expect(eventos.map((e) => e.event)).toContain('pointer_motion');
		expect(eventos.map((e) => e.event)).not.toContain('pointer_scroll');
		wrapper.unmount();
	});
});

describe('el touchpad sólo se ofrece con sesión y un escritorio con KVM', () => {
	const emitir = (payload: Record<string, unknown>) => {
		for (const o of oyentes) o({ payload });
	};
	const montarSinEstado = async (): Promise<VueWrapper> => {
		const wrapper = mount(TouchpadView, { props: { shown: true } });
		await flushPromises();
		return wrapper;
	};

	test('un escritorio sin KVM muestra «no disponible» y no ofrece superficie ni clics', async () => {
		const wrapper = await montarSinEstado();
		emitir({ device_id: 'pc', connected: true, kvm_available: false });
		await flushPromises();
		expect(wrapper.find('[role="application"]').exists()).toBe(false);
		expect(wrapper.findAll('button')).toHaveLength(0);
		expect(wrapper.text()).toContain('touchpad.unavailableTitle');
		wrapper.unmount();
	});

	test('sin sesión no se ofrece el touchpad', async () => {
		const wrapper = await montarSinEstado();
		expect(wrapper.find('[role="application"]').exists()).toBe(false);
		expect(wrapper.findAll('button')).toHaveLength(0);
		expect(wrapper.text()).toContain('touchpad.noSessionTitle');
		wrapper.unmount();
	});

	test('al desconectarse la sesión se oculta el touchpad', async () => {
		const wrapper = await montar(true);
		expect(wrapper.find('[role="application"]').exists()).toBe(true);
		emitir({ device_id: 'pc', connected: false });
		await flushPromises();
		expect(wrapper.find('[role="application"]').exists()).toBe(false);
		expect(wrapper.findAll('button')).toHaveLength(0);
		wrapper.unmount();
	});

	test('con dos sesiones, una con KVM y otra sin, se ofrece el touchpad', async () => {
		const wrapper = await montarSinEstado();
		emitir({ device_id: 'sin', connected: true, kvm_available: false });
		emitir({ device_id: 'con', connected: true, kvm_available: true });
		await flushPromises();
		expect(wrapper.find('[role="application"]').exists()).toBe(true);
		wrapper.unmount();
	});

	test('si el escritorio pierde el KVM con un dedo apoyado se cancela el gesto', async () => {
		const wrapper = await montar(true);
		await wrapper.find('[role="application"]').trigger('pointerdown', { pointerId: 1 });
		invocaciones.length = 0;

		emitir({ device_id: 'pc', connected: true, kvm_available: false });
		await flushPromises();
		expect(wrapper.find('[role="application"]').exists()).toBe(false);

		// Vuelve el KVM: la superficie arranca sin el dedo viejo apoyado.
		emitir({ device_id: 'pc', connected: true, kvm_available: true });
		await flushPromises();
		expect(wrapper.find('[role="application"]').classes()).toContain('bg-ui-surface/70');
		wrapper.unmount();
	});

	test('al reconectar tras un «no_session» el aviso de sin conexión desaparece sin un envío exitoso', async () => {
		const wrapper = await montar(true);
		falloDeEnvio = 'no_session';
		await wrapper.findAll('button')[0].trigger('click');
		await flushPromises();
		expect(wrapper.find('output').exists()).toBe(true);
		expect(wrapper.find('output').text()).toContain('touchpad.noConnection');

		emitir({ device_id: 'pc', connected: false });
		await flushPromises();
		emitir({ device_id: 'pc', connected: true, kvm_available: true });
		await flushPromises();

		// La sesión volvió y no hubo ningún envío nuevo: el aviso viejo no puede reaparecer.
		expect(wrapper.find('[role="application"]').exists()).toBe(true);
		expect(wrapper.find('output').exists()).toBe(false);
		wrapper.unmount();
	});
});
