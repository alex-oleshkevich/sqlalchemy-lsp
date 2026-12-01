"""Project base classes: the primary key lives on an abstract `Model` here."""
import datetime

from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

from columns import IntPk


class WithTimestamps:
    __abstract__ = True
    created_at: Mapped[datetime.datetime | None] = mapped_column()


class Base(DeclarativeBase):
    __abstract__ = True


class Model(WithTimestamps, Base):
    __abstract__ = True

    id: Mapped[IntPk]
