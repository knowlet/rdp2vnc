/* SPDX-License-Identifier: Apache-2.0 */
/*
 * Test-only observer loaded in the loopback FreeRDP client process. Read the
 * effective settings around the real connection, never credentials or PDUs.
 * FreeRDP writes DesktopResize into the Bitmap capability during activation.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <freerdp/freerdp.h>
#include <freerdp/settings.h>
#include <stdio.h>

BOOL freerdp_connect(freerdp *instance)
{
    typedef BOOL (*connect_fn)(freerdp *);
    connect_fn real_connect = (connect_fn)dlsym(RTLD_NEXT, "freerdp_connect");
    if (!real_connect)
        return FALSE;

    if (!instance || !instance->context || !instance->context->settings)
        return real_connect(instance);

    const BOOL requested =
        freerdp_settings_get_bool(instance->context->settings, FreeRDP_DesktopResize);
    const BOOL connected = real_connect(instance);
    if (connected && instance->context && instance->context->settings)
    {
        const BOOL active =
            freerdp_settings_get_bool(instance->context->settings, FreeRDP_DesktopResize);
        fprintf(stderr, "rdp2vnc-fixture: requested=%d active=%d\n", !!requested, !!active);
    }
    return connected;
}
