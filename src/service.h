/* SPDX-License-Identifier: MIT */
/*
 * The helper service: registers every CEC tunneling adapter with
 * nvidia-dp-cec.ko and relays between the module's requests and the adapter's
 * DPCD registers until SIGTERM/SIGINT.
 */
#ifndef SERVICE_H
#define SERVICE_H

#define SERVICE_CTL_DEVICE "/dev/nvidia-dp-cec"

#define SERVICE_POLL_MS 20          /* while tunneling is enabled without DP IRQ events
                                       (tracker F6), or while a transmit is pending */
#define SERVICE_IRQ_SAFETY_MS 1000  /* safety poll when DP IRQ events are armed (F16) */
#define SERVICE_IRQ_MAX_MISSES 3    /* consecutive unannounced adapter events before
                                       falling back to SERVICE_POLL_MS */
#define SERVICE_IDLE_MS 1000        /* nothing enabled */
#define SERVICE_STATE_CHECK_MS 1000 /* re-arm check (cect_ensure_state) */
#define SERVICE_RESCAN_MS 5000      /* hotplug / EDID changes */
#define SERVICE_TX_TIMEOUT_MS 2000  /* adapter never reported a TX result; under the
                                       CEC framework's own 2.1 s transmit timeout */

int service_run(void);

#endif
