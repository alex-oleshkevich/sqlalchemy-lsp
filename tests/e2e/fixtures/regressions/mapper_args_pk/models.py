"""Primary key declared through __mapper_args__."""
from sqlalchemy.orm import DeclarativeBase, Mapped


class Base(DeclarativeBase):
    pass


class Legacy(Base):
    __tablename__ = "legacy"
    code: Mapped[str]
    __mapper_args__ = {"primary_key": ["code"]}
