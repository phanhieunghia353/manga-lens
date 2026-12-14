import {readFileSync} from 'node:fs';
const metadata=JSON.parse(readFileSync(new URL('../package.json',import.meta.url),'utf8'));
export const APP_VERSION=metadata.version;
const {channel,iteration}=metadata.release;
if(!/^\d+\.\d+\.\d+$/.test(APP_VERSION)||!['alpha','beta','rc'].includes(channel)||!Number.isInteger(iteration)||iteration<1)throw new Error('Invalid release version metadata.');
export const RELEASE_TAG=`v${APP_VERSION}-${channel}.${iteration}`;
export const RELEASE_LABEL=`${APP_VERSION} ${{alpha:'Alpha',beta:'Beta',rc:'RC'}[channel]} ${iteration}`;
