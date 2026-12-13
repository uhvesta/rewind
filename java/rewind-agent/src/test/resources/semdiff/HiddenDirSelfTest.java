// Self-test for the semdiff-hidden mechanism: Payload is compiled into a directory that is NOT on the classpath,
// so it must only be reachable through -Dsemdiff.hidden and a URLClassLoader.
// semdiff-hidden: HiddenDirSelfTest.hidden

import java.io.File;
import java.net.URL;
import java.net.URLClassLoader;
import java.util.concurrent.Callable;

public class HiddenDirSelfTest {
    public static void main(String[] args) throws Exception {
        String dir = System.getProperty("semdiff.hidden");
        System.out.println("SEMDIFF hidden property set " + (dir != null && new File(dir).isDirectory()));
        try {
            Class.forName("Payload");
            System.out.println("SEMDIFF payload on classpath true");
        } catch (ClassNotFoundException e) {
            System.out.println("SEMDIFF payload on classpath false");
        }
        URLClassLoader loader = new URLClassLoader(new URL[]{new File(dir).toURI().toURL()},
                HiddenDirSelfTest.class.getClassLoader());
        Class<?> c = Class.forName("Payload", true, loader);
        @SuppressWarnings("unchecked")
        Callable<String> payload = (Callable<String>) c.getDeclaredConstructor().newInstance();
        System.out.println("SEMDIFF payload says " + payload.call());
        System.out.println("SEMDIFF payload loader is hidden loader " + (c.getClassLoader() == loader));
        loader.close();
    }
}
