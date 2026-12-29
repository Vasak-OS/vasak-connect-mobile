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

import { beforeEach, describe, expect, mock, spyOn, test } from 'bun:test';
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils';

const invocations: Array<{ command: string; args: Record<string, unknown> | undefined }> = [];
/** Error con el que rechaza `send_input`; `null` deja que el envío salga bien. */
let sendFailure: string | null = null;

const core = await import('@tauri-apps/api/core');
mock.module('@tauri-apps/api/core', () => ({
	...core,
	invoke: async (command: string, args?: Record<string, unknown>) => {
		invocations.push({ command, args });
		if (command === 'send_input' && sendFailure !== null) throw sendFailure;
		return undefined;
	},
}));

// El touchpad sólo se ofrece con sesión y KVM: el doble de `listen` guarda el
// oyente de `sync-status` para que cada prueba pueda emitir el estado.
const eventModule = await import('@tauri-apps/api/event');
const listeners: Array<(e: { payload: unknown }) => void> = [];
mock.module('@tauri-apps/api/event', () => ({
	...eventModule,
	listen: async (_name: string, handler: (e: { payload: unknown }) => void) => {
		listeners.push(handler);
		return () => {};
	},
}));

const { default: TouchpadView } = await import('../src/views/TouchpadView.vue');
const { TouchpadGestures } = await import('../src/tools/touchpad');

beforeEach(() => {
	invocations.length = 0;
	listeners.length = 0;
	sendFailure = null;
});

async function mountView(shown: boolean): Promise<VueWrapper> {
	const wrapper = mount(TouchpadView, { props: { shown } });
	// Sesión viva con un escritorio que soporta KVM.
	await flushPromises();
	for (const o of listeners) o({ payload: { device_id: 'pc', connected: true, kvm_available: true } });
	await flushPromises();
	return wrapper;
}

const inputSends = () => invocations.filter((i) => i.command === 'send_input');

describe('la vista del touchpad al ocultarse', () => {
	test('con la vista visible, un clic manda la entrada al escritorio', async () => {
		const wrapper = await mountView(true);
		await wrapper.findAll('button')[0].trigger('click');
		await flushPromises();
		expect(inputSends()).toHaveLength(1);
		// Un solo envío con el par completo, para que el backend nunca parta press/release.
		expect(inputSends()[0].args?.events).toEqual([
			{ event: 'pointer_button', button: 'left', pressed: true },
			{ event: 'pointer_button', button: 'left', pressed: false },
		]);
		wrapper.unmount();
	});

	test('con la vista oculta, un flush que llega tarde no manda la entrada', async () => {
		const wrapper = await mountView(false);
		await wrapper.findAll('button')[0].trigger('click');
		await flushPromises();
		expect(inputSends()).toHaveLength(0);
		wrapper.unmount();
	});

	test('al ocultarse se olvida el dedo que quedó apoyado', async () => {
		const wrapper = await mountView(true);
		const surface = wrapper.find('[role="application"]');
		await surface.trigger('pointerdown', { pointerId: 1 });
		expect(surface.classes()).toContain('bg-ui-surface');

		await wrapper.setProps({ shown: false });
		expect(surface.classes()).toContain('bg-ui-surface/70');
		wrapper.unmount();
	});
	test('soltar un dedo descartado al ocultar no apaga la superficie si otro sigue apoyado', async () => {
		const wrapper = await mountView(true);
		const surface = wrapper.find('[role="application"]');
		await surface.trigger('pointerdown', { pointerId: 1 });
		await wrapper.setProps({ shown: false });
		await wrapper.setProps({ shown: true });
		await surface.trigger('pointerdown', { pointerId: 2 });
		await surface.trigger('pointerup', { pointerId: 1 });

		// El dedo 2 sigue abajo: la superficie tiene que seguir activa.
		expect(surface.classes()).toContain('bg-ui-surface');
		expect(surface.classes()).not.toContain('bg-ui-surface/70');

		await surface.trigger('pointerup', { pointerId: 2 });
		expect(surface.classes()).toContain('bg-ui-surface/70');
		wrapper.unmount();
	});

	test('un pointercancel de un dedo no apaga la superficie ni corta el movimiento del otro', async () => {
		const wrapper = await mountView(true);
		const surface = wrapper.find('[role="application"]');
		await surface.trigger('pointerdown', { pointerId: 1, clientX: 10, clientY: 10 });
		await surface.trigger('pointerdown', { pointerId: 2, clientX: 100, clientY: 100 });
		await surface.trigger('pointercancel', { pointerId: 1 });

		// El dedo 2 sigue apoyado: la superficie tiene que seguir activa.
		expect(surface.classes()).toContain('bg-ui-surface');
		expect(surface.classes()).not.toContain('bg-ui-surface/70');

		invocations.length = 0;
		await surface.trigger('pointermove', { pointerId: 2, clientX: 100, clientY: 200 });
		await surface.trigger('pointerup', { pointerId: 2 });
		await flushPromises();

		const sentEvents = inputSends().flatMap((i) => i.args?.events as Array<{ event: string }>);
		expect(sentEvents.map((e) => e.event)).toContain('pointer_motion');

		// Con el último dedo levantado la superficie vuelve a su estado en reposo.
		expect(surface.classes()).toContain('bg-ui-surface/70');
		wrapper.unmount();
	});

	test('ocultar cancela el gesto en curso: el dedo nuevo mueve el puntero y no hace scroll', async () => {
		const wrapper = await mountView(true);
		const surface = wrapper.find('[role="application"]');
		// Un dedo queda apoyado en medio de un gesto cuando se oculta la vista.
		await surface.trigger('pointerdown', { pointerId: 1, clientX: 10, clientY: 10 });
		await wrapper.setProps({ shown: false });
		await wrapper.setProps({ shown: true });
		invocations.length = 0;

		// Al reabrir, un dedo nuevo se apoya y se mueve: si el reconocedor no se
		// reinició, todavía cuenta el dedo viejo y esto sería un scroll de dos dedos.
		await surface.trigger('pointerdown', { pointerId: 2, clientX: 100, clientY: 100 });
		await surface.trigger('pointermove', { pointerId: 2, clientX: 100, clientY: 200 });
		await surface.trigger('pointerup', { pointerId: 2 });
		await flushPromises();

		const sentEvents = inputSends().flatMap((i) => i.args?.events as Array<{ event: string }>);
		expect(sentEvents.map((e) => e.event)).toContain('pointer_motion');
		expect(sentEvents.map((e) => e.event)).not.toContain('pointer_scroll');
		wrapper.unmount();
	});
});

describe('el touchpad sólo se ofrece con sesión y un escritorio con KVM', () => {
	const emit = (payload: Record<string, unknown>) => {
		for (const o of listeners) o({ payload });
	};
	const mountWithoutState = async (): Promise<VueWrapper> => {
		const wrapper = mount(TouchpadView, { props: { shown: true } });
		await flushPromises();
		return wrapper;
	};

	test('un escritorio sin KVM muestra «no disponible» y no ofrece superficie ni clics', async () => {
		const wrapper = await mountWithoutState();
		emit({ device_id: 'pc', connected: true, kvm_available: false });
		await flushPromises();
		expect(wrapper.find('[role="application"]').exists()).toBe(false);
		expect(wrapper.findAll('button')).toHaveLength(0);
		expect(wrapper.text()).toContain('touchpad.unavailableTitle');
		wrapper.unmount();
	});

	test('sin sesión no se ofrece el touchpad', async () => {
		const wrapper = await mountWithoutState();
		expect(wrapper.find('[role="application"]').exists()).toBe(false);
		expect(wrapper.findAll('button')).toHaveLength(0);
		expect(wrapper.text()).toContain('touchpad.noSessionTitle');
		wrapper.unmount();
	});

	test('al desconectarse la sesión se oculta el touchpad', async () => {
		const wrapper = await mountView(true);
		expect(wrapper.find('[role="application"]').exists()).toBe(true);
		emit({ device_id: 'pc', connected: false });
		await flushPromises();
		expect(wrapper.find('[role="application"]').exists()).toBe(false);
		expect(wrapper.findAll('button')).toHaveLength(0);
		wrapper.unmount();
	});

	test('con dos sesiones, una con KVM y otra sin, se ofrece el touchpad', async () => {
		const wrapper = await mountWithoutState();
		emit({ device_id: 'sin', connected: true, kvm_available: false });
		emit({ device_id: 'con', connected: true, kvm_available: true });
		await flushPromises();
		expect(wrapper.find('[role="application"]').exists()).toBe(true);
		wrapper.unmount();
	});

	test('si el escritorio pierde el KVM con un dedo apoyado se cancela el gesto', async () => {
		const cancel = spyOn(TouchpadGestures.prototype, 'cancel');
		const wrapper = await mountView(true);
		await wrapper.find('[role="application"]').trigger('pointerdown', { pointerId: 1 });
		cancel.mockClear();

		emit({ device_id: 'pc', connected: true, kvm_available: false });
		await flushPromises();
		expect(wrapper.find('[role="application"]').exists()).toBe(false);
		// El reconocedor se reinicia: no queda el dedo viejo contando como contacto.
		expect(cancel).toHaveBeenCalledTimes(1);

		// Vuelve el KVM: la superficie arranca sin el dedo viejo apoyado.
		emit({ device_id: 'pc', connected: true, kvm_available: true });
		await flushPromises();
		expect(wrapper.find('[role="application"]').classes()).toContain('bg-ui-surface/70');
		cancel.mockRestore();
		wrapper.unmount();
	});

	test('un envío agendado que se vacía justo tras perder el KVM no llega al escritorio', async () => {
		const wrapper = await mountView(true);
		invocations.length = 0;
		// Se agenda el clic (queda en el microtask pendiente) y, antes de que corra
		// el flush, llega que el escritorio ya no soporta KVM.
		(wrapper.findAll('button')[0].element as HTMLElement).click();
		emit({ device_id: 'pc', connected: true, kvm_available: false });
		await flushPromises();
		expect(inputSends()).toHaveLength(0);
		wrapper.unmount();
	});

	test('al reconectar tras un «no_session» el aviso de sin conexión desaparece sin un envío exitoso', async () => {
		const wrapper = await mountView(true);
		sendFailure = 'no_session';
		await wrapper.findAll('button')[0].trigger('click');
		await flushPromises();
		expect(wrapper.find('output').exists()).toBe(true);
		expect(wrapper.find('output').text()).toContain('touchpad.noConnection');

		emit({ device_id: 'pc', connected: false });
		await flushPromises();
		emit({ device_id: 'pc', connected: true, kvm_available: true });
		await flushPromises();

		// La sesión volvió y no hubo ningún envío nuevo: el aviso viejo no puede reaparecer.
		expect(wrapper.find('[role="application"]').exists()).toBe(true);
		expect(wrapper.find('output').exists()).toBe(false);
		wrapper.unmount();
	});
});
