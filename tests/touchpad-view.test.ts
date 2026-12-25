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

const core = await import('@tauri-apps/api/core');
mock.module('@tauri-apps/api/core', () => ({
	...core,
	invoke: async (comando: string, args?: Record<string, unknown>) => {
		invocaciones.push({ comando, args });
		return undefined;
	},
}));

const { default: TouchpadView } = await import('../src/views/TouchpadView.vue');

beforeEach(() => {
	invocaciones.length = 0;
});

function montar(shown: boolean): VueWrapper {
	return mount(TouchpadView, { props: { shown } });
}

const enviosDeEntrada = () => invocaciones.filter((i) => i.comando === 'send_input');

describe('la vista del touchpad al ocultarse', () => {
	test('con la vista visible, un clic manda la entrada al escritorio', async () => {
		const wrapper = montar(true);
		await wrapper.findAll('button')[0].trigger('click');
		await flushPromises();
		expect(enviosDeEntrada()).toHaveLength(1);
		wrapper.unmount();
	});

	test('con la vista oculta, un flush que llega tarde no manda la entrada', async () => {
		const wrapper = montar(false);
		await wrapper.findAll('button')[0].trigger('click');
		await flushPromises();
		expect(enviosDeEntrada()).toHaveLength(0);
		wrapper.unmount();
	});

	test('al ocultarse se olvida el dedo que quedó apoyado', async () => {
		const wrapper = montar(true);
		const superficie = wrapper.find('[role="application"]');
		await superficie.trigger('pointerdown', { pointerId: 1 });
		expect(superficie.classes()).toContain('bg-ui-surface');

		await wrapper.setProps({ shown: false });
		expect(superficie.classes()).toContain('bg-ui-surface/70');
		wrapper.unmount();
	});
});
