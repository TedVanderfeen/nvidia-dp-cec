/* SPDX-License-Identifier: MIT */
/*
 * The helper service: registers every CEC tunneling adapter with
 * nvidia-dp-cec.ko and relays between the module's requests and the adapter's
 * DPCD registers until SIGTERM/SIGINT.
 */
#ifndef SERVICE_H
#define SERVICE_H

#define SERVICE_CTL_DEVICE "/dev/nvidia-dp-cec"

/* Loop timing: pump.h */
#define SERVICE_TX_TIMEOUT_MS 2000  /* adapter never reported a TX result; under the
                                       CEC framework's own 2.1 s transmit timeout */
#define SERVICE_CONNECTOR_WAIT_MS 10000  /* a new adapter waits this long for its DRM
                                            connector's EDID (tracker F33) */
#define SERVICE_CONNECTOR_RESCAN_MS 500  /* rescan interval meanwhile */

int service_run(void);

#endif
