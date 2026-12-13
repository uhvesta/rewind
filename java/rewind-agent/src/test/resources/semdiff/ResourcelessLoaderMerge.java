// A1:BC-04: frame computation needs the common superclass of two types. For a loader that serves no class bytes as
// resources the agent used to guess java/lang/Object, so the transformed class failed verification. The transform
// must instead be abandoned (class defined exactly as supplied, coverage gap recorded) or succeed with real types.
// semdiff-hidden: ResourcelessLoaderMerge.hidden

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.net.URL;
import java.nio.file.Files;
import java.util.Collections;
import java.util.Enumeration;

public class ResourcelessLoaderMerge {
    /** Defines classes from a directory but answers every resource lookup with "not found". */
    static final class Mute extends ClassLoader {
        private final File dir;

        Mute(File dir) {
            super(ResourcelessLoaderMerge.class.getClassLoader());
            this.dir = dir;
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> c = findLoadedClass(name);
                if (c == null) {
                    File f = new File(dir, name.replace('.', '/') + ".class");
                    if (!f.isFile()) {
                        return super.loadClass(name, resolve);
                    }
                    try {
                        byte[] b = Files.readAllBytes(f.toPath());
                        c = defineClass(name, b, 0, b.length);
                    } catch (IOException e) {
                        throw new ClassNotFoundException(name, e);
                    }
                }
                if (resolve) {
                    resolveClass(c);
                }
                return c;
            }
        }

        @Override
        public URL getResource(String n) {
            return null;
        }

        @Override
        public InputStream getResourceAsStream(String n) {
            return null;
        }

        @Override
        public Enumeration<URL> getResources(String n) {
            return Collections.emptyEnumeration();
        }
    }

    private static String call(ClassLoader loader, String cls, String method, Class<?> type, Object arg) {
        try {
            Class<?> c = loader.loadClass(cls);
            Object r = type == null
                    ? c.getMethod(method).invoke(null)
                    : c.getMethod(method, type).invoke(null, arg);
            return String.valueOf(r);
        } catch (Throwable t) {
            Throwable c = t.getCause() != null ? t.getCause() : t;
            return "THREW " + c.getClass().getName();
        }
    }

    public static void main(String[] args) throws Exception {
        File dir = new File(System.getProperty("semdiff.hidden"));

        // Merge-needing classes defined before Base/B/C: their hierarchy is unknown at transform time.
        Mute cold = new Mute(dir);
        cold.loadClass("Spawner");
        cold.loadClass("Merge");
        System.out.println("SEMDIFF cold go(true)=" + call(cold, "Merge", "go", boolean.class, true)
                + " go(false)=" + call(cold, "Merge", "go", boolean.class, false));
        System.out.println("SEMDIFF cold loop=" + call(cold, "Merge", "loop", int.class, 7));
        System.out.println("SEMDIFF cold spawner=" + call(cold, "Spawner", "go", null, null));

        // Base/B/C defined first: the same loader already described them, so the merge resolves.
        Mute warm = new Mute(dir);
        warm.loadClass("Base");
        warm.loadClass("B");
        warm.loadClass("C");
        System.out.println("SEMDIFF warm go(true)=" + call(warm, "Merge", "go", boolean.class, true)
                + " go(false)=" + call(warm, "Merge", "go", boolean.class, false));
        System.out.println("SEMDIFF warm loop=" + call(warm, "Merge", "loop", int.class, 7));
        System.out.println("SEMDIFF warm spawner=" + call(warm, "Spawner", "go", null, null));
    }
}
