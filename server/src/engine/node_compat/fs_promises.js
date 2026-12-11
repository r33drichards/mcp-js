import { promises } from 'node:fs';

export default promises;
export const {
    access, appendFile, chmod, chown, copyFile, cp, glob,
    lchown, link, lstat, lutimes, mkdir, mkdtemp, open,
    opendir, readdir, readFile, readlink, realpath, rename,
    rm, rmdir, stat, statfs, symlink, truncate, unlink,
    utimes, watch, writeFile, constants,
} = promises;
