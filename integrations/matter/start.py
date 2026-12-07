"""Start Python Matter Server with the unfr0zen vendor descriptors registered."""

from importlib.metadata import version

SUPPORTED_VERSION = "8.1.2"


def main():
    installed = version("python-matter-server")
    if installed != SUPPORTED_VERSION:
        raise SystemExit(f"Requires python-matter-server {SUPPORTED_VERSION}, found {installed}")
    # CHIP registers these classes when their module is imported. Do this
    # before importing the server's native controller.
    import theme_cluster  # noqa: F401
    from matter_server.server.__main__ import main as serve

    serve()


if __name__ == "__main__":
    main()
